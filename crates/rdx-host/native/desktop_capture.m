#import "desktop_capture.h"
#include "capture_stop.h"
#include "capture_repoint.h"
#include "capture_rate.h"
#include "desktop_capture_size.h"
#if !RDX_RELEASE_HOST
#include "audio_tap.h"
#endif
#import "app_window.h"
#import "still_capture.h"
#import "viewing_notice.h"
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <os/log.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <time.h>
#include <math.h>
#include <string.h>

/* The whole display, less RDX Host's own notice that the screen is viewed: the person at this
   Mac sees it, the viewer is not shown it. */
static SCContentFilter *rdx_display_filter(SCDisplay *display, SCShareableContent *content) {
    uint32_t notice = rdx_viewing_notice_window_id();
    NSMutableArray<SCWindow *> *hidden = [NSMutableArray array];
    if (notice != 0) {
        for (SCWindow *window in content.windows) {
            if (window.windowID == notice) [hidden addObject:window];
        }
    }
    return [[SCContentFilter alloc] initWithDisplay:display excludingWindows:hidden];
}

@interface RDXDesktopCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
    atomic_bool _acceptFrames;
    int64_t _lastTimestamp;
    int16_t _audioSamples[960];
    size_t _audioFrames;
    CMTime _audioBlockTime;
    CMTime _audioExpectedTime;
    int64_t _lastAudioTimestamp;
    uint64_t _audioRefusedCount;
    /* Host-clock time from a frame's presentation to its delivery here, and for a frame delivered before its
       presentation time, how much before. */
    rdx_latency_histogram _deliveryAge;
    rdx_latency_histogram _deliveryEarly;
    /* Orders configuration updates and the stop (capture_stop.h). Main thread only. */
    rdx_capture_stop _stop;
#if !RDX_RELEASE_HOST
    /* The development stop fault for the current stop, read when it was requested. */
    BOOL _stopWedged;
#endif
    /* Re-pointing at another display (capture_repoint.h). The main thread drives the gate;
       the output queue asks it for every sample, under the lock. */
    os_unfair_lock _repointLock;
    rdx_capture_repoint _repoint;
    /* The newest request's display, sampling rate, stream size and bounds in points. */
    uint32_t _repointDisplay;
    uint32_t _repointFps;
    rdx_capture_size _repointSize;
    CGRect _repointBounds;
    /* The update that waits for the gate's turn, as RDX_REPOINT_UPDATE_* bits. */
    uint32_t _repointWaiting;
    /* The display's geometry was taken since its first sample passed. */
    BOOL _repointCommitted;
    /* For the hardware measurement: when the first sample passed, and how many passed since,
       of which how many showed another rectangle than the display's. Under the lock. */
    uint64_t _repointShownMs;
    uint32_t _repointPassed;
    uint32_t _repointOldAfter;
    /* The request whose first sample reached the callbacks; the re-point is shown only then.
       Under the lock. */
    uint32_t _repointDeliveredSerial;
    /* The old stream stops for a new one of the display, through the stop machine. */
    BOOL _restarting;
    /* A stream lost while no stop was requested waits for a re-point. */
    BOOL _followsDisplays;
    /* The stream ran at least once. */
    BOOL _hasRun;
    /* The tags of the first 420v sample were logged. Output queue only. */
    BOOL _nv12TagsLogged;
@public
    _Atomic uint32_t _expectedPixelFormat;
    /* The sound source asked for before begin, and the one capture took. Main thread. */
    uint32_t _audioRequest;
    uint32_t _audioSource;
#if !RDX_RELEASE_HOST
    /* The running Core Audio tap, from begin until capture finishes (audio_tap.h). Main thread. */
    rdx_audio_tap *_tap;
    /* The tap's start was answered or given up on, so a late answer is closed. */
    BOOL _tapDecided;
    /* The tap is closing: capture finishes once it has. */
    BOOL _tapClosing;
    /* Capture would have finished, and waits for the tap's close. */
    BOOL _finishWaiting;
#endif
    /* One application's window (app_window.h): the application's bundle identifier set before begin, nil to capture
       the display; its process, window and owner; the window's frame and title as last read; the part of it shown as
       requested, as the stream runs with it and as the stream refused it; the size in points the viewer asks for,
       the size the window was last asked for, how many times it was asked for that size, whether the poll asks again,
       and which resize outcomes were logged; whether the window's frame was checked against the usable area and
       whether it is due to be moved back into it; the state reported (rdx_desktop_capture_app_state); and what ends
       capture when an ended window's session is not stopped. Main thread. */
    NSString *_appBundle;
    pid_t _appPid;
    /* The windows of the display the stream was prepared for, read when it was chosen, which
       tell the stream's filter which window is RDX Host's viewing notice. Main thread. */
    SCShareableContent *_preparedContent;
    CGWindowID _appWindow;
    SCRunningApplication *_appOwner;
    CGRect _appFrame;
    rdx_app_rect _appShown;
    rdx_app_rect _appApplied;
    rdx_app_rect _appRefused;
    NSString *_appTitle;
    uint32_t _appAskWidth;
    uint32_t _appAskHeight;
    uint32_t _appAskedWidth;
    uint32_t _appAskedHeight;
    uint32_t _appResizeTries;
    BOOL _appResizeAgain;
    BOOL _appResizeRefused;
    BOOL _appResizeNoWindow;
    BOOL _appPlaceChecked;
    BOOL _appPlaceDue;
    /* Reads the window's frame while the stream runs. */
    dispatch_source_t _appPoll;
    rdx_desktop_app_state _appState;
    dispatch_source_t _appEndBackstop;
}
@property(nonatomic) rdx_desktop_capture_config config;
@property(nonatomic) rdx_desktop_capture_state state;
@property(nonatomic) rdx_desktop_geometry geometry;
@property(nonatomic) rdx_desktop_frame_callback frameCallback;
@property(nonatomic) rdx_desktop_audio_callback audioCallback;
@property(nonatomic) rdx_desktop_state_callback stateCallback;
@property(nonatomic) void *context;
/* Optional, set only before begin: sees every complete screen sample before the frame callback. */
@property(nonatomic) rdx_desktop_pixel_callback pixelCallback;
@property(nonatomic) void *pixelContext;
/* RDX_DESKTOP_PIXELS_*, set before begin or updated dynamically while running. */
@property(nonatomic) uint32_t pixelFormat;
@property(nonatomic) BOOL appliedNv12;
@property(nonatomic) int refusedNv12;
@property(nonatomic, strong) dispatch_queue_t outputQueue;
@property(nonatomic, strong) dispatch_queue_t audioOutputQueue;
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic) BOOL screenRegistered;
@property(nonatomic) BOOL audioRegistered;
@property(nonatomic, strong) dispatch_source_t firstFrameDeadline;
@property(nonatomic, strong) dispatch_source_t cleanupDeadline;
@property(nonatomic, strong) dispatch_source_t stopTimer;
@property(nonatomic) uint64_t stopTimerMs;
@property(nonatomic, strong) dispatch_source_t repointTimer;
@property(nonatomic) uint64_t repointTimerMs;
/* Ends capture when a lost stream got no re-point request in time. */
@property(nonatomic, strong) dispatch_source_t lostTimer;
/* Gives up waiting for the tap's start (RDX_TAP_START_WAIT_MS). */
@property(nonatomic, strong) dispatch_source_t tapDeadline;
/* A cursor or size change arrived after the stop was requested; logged once. */
@property(nonatomic) BOOL deferredUpdateLogged;
/* One configuration update runs at a time; cursor and size changes wait and merge. */
@property(nonatomic, readonly) BOOL configurationUpdating;
@property(nonatomic, strong) RDXDesktopCapture *lifetime;
@property(nonatomic, strong) SCStreamConfiguration *configuration;
/* The requested cursor drawing, the value the stream runs with, and a value the stream
   refused, which is not retried until a different value is requested. */
@property(nonatomic) BOOL showsCursor;
@property(nonatomic) BOOL appliedShowsCursor;
@property(nonatomic) int32_t refusedShowsCursor;
/* The viewer's box (0 x 0 for native), the stream size it fits to, the size the stream runs
   at, and a size the stream refused. Sizes are zero until the display is known. */
@property(nonatomic) uint32_t viewportWidth;
@property(nonatomic) uint32_t viewportHeight;
@property(nonatomic) rdx_capture_size requestedSize;
@property(nonatomic) rdx_capture_size appliedSize;
@property(nonatomic) rdx_capture_size refusedSize;
/* The sampling rate when set before begin; zero samples at the config's fps. */
@property(nonatomic) uint32_t captureRate;
- (void)begin;
- (void)end:(uint32_t)outcome;
@end

int32_t rdx_desktop_display_pixels(uint32_t display_id, uint32_t *width, uint32_t *height) {
    if (!width || !height) return 0;
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display_id);
    if (!mode) return 0;
    size_t modePoints = CGDisplayModeGetWidth(mode);
    size_t modePixels = CGDisplayModeGetPixelWidth(mode);
    CGDisplayModeRelease(mode);
    CGRect bounds = CGDisplayBounds(display_id);
    if (!modePoints || !modePixels || !isfinite(bounds.size.width) || !isfinite(bounds.size.height))
        return 0;
    /* Bounds follow rotation while the mode may not, so apply the uniform backing scale. */
    double scale = (double)modePixels / (double)modePoints;
    double pixelWidth = round(bounds.size.width * scale);
    double pixelHeight = round(bounds.size.height * scale);
    if (!(pixelWidth >= 1 && pixelHeight >= 1 && pixelWidth <= UINT32_MAX && pixelHeight <= UINT32_MAX))
        return 0;
    *width = (uint32_t)pixelWidth;
    *height = (uint32_t)pixelHeight;
    return 1;
}

int32_t rdx_desktop_capture_quality_plan(uint32_t native_width, uint32_t native_height, uint32_t box_width,
    uint32_t box_height, uint32_t long_edge_permille, rdx_capture_quality_plan *plan) {
    /* The config video_session.m creates a session's capture with. */
    const rdx_desktop_capture_config config = {RDX_CAPTURE_SESSION_MAX_EDGE, RDX_CAPTURE_SESSION_MAX_EDGE,
        RDX_CAPTURE_STANDARD_FPS};
    rdx_capture_quality_plan planned;
    if (!plan || !rdx_capture_size_for_viewport(native_width, native_height, box_width, box_height, &config,
            &planned.fit) ||
        !rdx_capture_size_for_quality(native_width, native_height, box_width, box_height, long_edge_permille,
            &config, &planned.box, &planned.capture)) return 0;
    *plan = planned;
    return 1;
}

/* A time on clock (NULL for the host clock) in host-clock microseconds, or 0 when it
   cannot be converted. */
static int64_t rdx_host_time_us_of(CMTime time, CMClockRef clock) {
    CMClockRef host = CMClockGetHostTimeClock();
    if (clock && host && clock != host) time = CMSyncConvertTime(time, clock, host);
    CMTime micros = CMTimeConvertScale(time, 1000000, kCMTimeRoundingMethod_RoundTowardZero);
    return CMTIME_IS_NUMERIC(micros) && micros.epoch == 0 ? micros.value : 0;
}

int64_t rdx_desktop_host_time_us(void) {
    return rdx_host_time_us_of(CMClockGetTime(CMClockGetHostTimeClock()), NULL);
}

/* The geometry of display_id as it is now, at a new revision. */
static BOOL rdx_display_geometry_of(CGDirectDisplayID display_id, rdx_desktop_geometry *geometry) {
    if (!display_id || !geometry) return NO;
    uint32_t width = 0, height = 0;
    if (!rdx_desktop_display_pixels(display_id, &width, &height)) return NO;
    CGRect bounds = CGDisplayBounds(display_id);
    static uint64_t nextGeometryRevision = 1;
    if (nextGeometryRevision == UINT64_MAX ||
        !isfinite(bounds.origin.x) || !isfinite(bounds.origin.y) ||
        !isfinite(bounds.size.width) || !isfinite(bounds.size.height) ||
        bounds.size.width <= 0 || bounds.size.height <= 0) return NO;
    *geometry = (rdx_desktop_geometry){
        .display_id = display_id,
        .pixel_width = width,
        .pixel_height = height,
        .revision = nextGeometryRevision,
        .x = bounds.origin.x,
        .y = bounds.origin.y,
        .width = bounds.size.width,
        .height = bounds.size.height,
        .rotation = CGDisplayRotation(display_id),
    };
    nextGeometryRevision++;
    return YES;
}

static BOOL rdx_display_geometry_from_display(SCDisplay *display, rdx_desktop_geometry *geometry) {
    return display && rdx_display_geometry_of(display.displayID, geometry);
}

static BOOL rdx_display_geometry_matches_display(const rdx_desktop_geometry *geometry) {
    CGRect expected = CGRectMake(geometry->x, geometry->y, geometry->width, geometry->height);
    uint32_t width = 0, height = 0;
    return CGDisplayIsOnline(geometry->display_id) &&
        CGRectEqualToRect(CGDisplayBounds(geometry->display_id), expected) &&
        rdx_desktop_display_pixels(geometry->display_id, &width, &height) &&
        width == geometry->pixel_width && height == geometry->pixel_height &&
        CGDisplayRotation(geometry->display_id) == geometry->rotation;
}

/* Whether display_id went away: offline, or mirroring another display. */
static BOOL rdx_display_gone(CGDirectDisplayID display_id) {
    return !CGDisplayIsOnline(display_id) || CGDisplayMirrorsDisplay(display_id) != kCGNullDirectDisplay;
}

/* Whether the system has no display to show: none online that mirrors no other. A list that
   cannot be read counts as one to show, which keeps the shorter wait. */
static BOOL rdx_no_display_to_show(void) {
    CGDirectDisplayID displays[32];
    uint32_t count = 0;
    if (CGGetOnlineDisplayList(32, displays, &count) != kCGErrorSuccess) return NO;
    for (uint32_t i = 0; i < count; i++) {
        if (CGDisplayMirrorsDisplay(displays[i]) == kCGNullDirectDisplay) return NO;
    }
    return YES;
}

static BOOL rdx_audio_format(const AudioStreamBasicDescription *format, BOOL *floating, BOOL *planar) {
    if (!format || format->mFormatID != kAudioFormatLinearPCM ||
        format->mSampleRate != 48000 || format->mChannelsPerFrame != 2 ||
        format->mFramesPerPacket != 1) return NO;
    AudioFormatFlags flags = format->mFormatFlags;
    AudioFormatFlags allowed = kAudioFormatFlagIsFloat | kAudioFormatFlagIsSignedInteger |
        kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved;
    if ((flags & ~allowed) || !(flags & kAudioFormatFlagIsPacked)) return NO;
    *floating = (flags & kAudioFormatFlagIsFloat) != 0;
    *planar = (flags & kAudioFormatFlagIsNonInterleaved) != 0;
    if (*floating == ((flags & kAudioFormatFlagIsSignedInteger) != 0) ||
        format->mBitsPerChannel != (*floating ? 32u : 16u)) return NO;
    uint32_t bytesPerFrame = (*floating ? 4u : 2u) * (*planar ? 1u : 2u);
    return format->mBytesPerFrame == bytesPerFrame && format->mBytesPerPacket == bytesPerFrame;
}

static BOOL rdx_audio_sample(const AudioBufferList *buffers, BOOL floating, BOOL planar,
    size_t frame, size_t channel, int16_t *sample) {
    size_t index = planar ? frame : frame * 2 + channel;
    const uint8_t *bytes = buffers->mBuffers[planar ? channel : 0].mData;
    if (floating) {
        float value;
        memcpy(&value, bytes + index * sizeof(value), sizeof(value));
        if (!isfinite(value)) return NO;
        if (value <= -1.0f) *sample = INT16_MIN;
        else if (value >= 1.0f) *sample = INT16_MAX;
        else *sample = (int16_t)lrintf(value * 32767.0f);
    } else {
        memcpy(sample, bytes + index * sizeof(*sample), sizeof(*sample));
    }
    return YES;
}

@implementation RDXDesktopCapture
- (instancetype)init {
    self = [super init];
    if (self) {
        atomic_init(&_acceptFrames, false);
        /* Frames are on the input-to-photon path, so they run at the highest QoS. Audio runs on its
           own serial queue so screen callbacks never delay sound delivery. */
        _outputQueue = dispatch_queue_create("rdx.desktop.frames",
            dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        _audioOutputQueue = dispatch_queue_create("rdx.desktop.audio",
            dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        _showsCursor = YES;
        _appliedShowsCursor = YES;
        _refusedShowsCursor = -1;
    }
    return self;
}
- (void)setPhase:(uint32_t)phase {
    rdx_desktop_capture_state state = self.state;
    state.phase = phase;
    self.state = state;
}
static BOOL rdx_same_size(rdx_capture_size left, rdx_capture_size right) {
    return left.width == right.width && left.height == right.height;
}
/* Fits the display into the viewer's box. Reads only the stored geometry, never re-reads
   or re-stamps it, so input geometry and its revision stay the same. */
- (BOOL)fitViewport:(rdx_capture_size *)size {
    /* One application's window fits the part of the window shown, in the display's pixels. */
    if (_appBundle) {
        rdx_desktop_capture_config config = self.config;
        return rdx_app_window_output(_appShown, [self displayScale], self.viewportWidth, self.viewportHeight,
            &config, size);
    }
    return [self fitWidth:self.geometry.pixel_width height:self.geometry.pixel_height size:size];
}
/* Fits native pixels of a display into the viewer's box. */
- (BOOL)fitWidth:(uint32_t)width height:(uint32_t)height size:(rdx_capture_size *)size {
    rdx_desktop_capture_config config = self.config;
    return rdx_capture_size_for_viewport(width, height, self.viewportWidth, self.viewportHeight, &config, size);
}
#if !RDX_RELEASE_HOST
/* How long capture waits for the tap's start before it takes ScreenCaptureKit's sound. */
static const uint64_t RDX_TAP_START_WAIT_MS = 2000;
#endif
static os_log_t rdx_capture_log(void) {
    static os_log_t log;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ log = os_log_create("dev.panicisreal.rdx.host", "capture"); });
    return log;
}
static BOOL rdx_capture_is_bgra(CVPixelBufferRef pixels) {
    return CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_32BGRA && !CVPixelBufferIsPlanar(pixels);
}
static BOOL rdx_capture_is_nv12(CVPixelBufferRef pixels) {
    return CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
        CVPixelBufferIsPlanar(pixels) && CVPixelBufferGetPlaneCount(pixels) == 2;
}
static uint64_t rdx_capture_now_ms(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_MSEC;
}
/* Error domains are logged by short name and codes as numbers, never descriptions. */
static rdx_stop_domain rdx_stop_domain_of(NSError *error) {
    if (!error) return RDX_STOP_DOMAIN_NONE;
    if ([error.domain isEqualToString:SCStreamErrorDomain]) return RDX_STOP_DOMAIN_STREAM;
    if ([error.domain isEqualToString:NSCocoaErrorDomain]) return RDX_STOP_DOMAIN_COCOA;
    return RDX_STOP_DOMAIN_OTHER;
}
static const char *rdx_stop_domain_name(rdx_stop_domain domain) {
    switch (domain) {
    case RDX_STOP_DOMAIN_NONE: return "none";
    case RDX_STOP_DOMAIN_STREAM: return "scstream";
    case RDX_STOP_DOMAIN_COCOA: return "cocoa";
    default: return "other";
    }
}
#if !RDX_RELEASE_HOST
/* Development hosts read RDXDevelopmentCaptureStopFault at each stop. "wedge" simulates
   replayd crashing during the stop: the stop still reaches ScreenCaptureKit, but neither
   attempt's completion nor the delegate's stop is acted on, so the cleanup turns uncertain
   and the host's recovery runs. Any other value is ignored and logged once. */
static BOOL rdx_capture_stop_fault_wedges(void) {
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXDevelopmentCaptureStopFault"];
    if (![value isKindOfClass:NSString.class] || [(NSString *)value length] == 0) return NO;
    if ([(NSString *)value isEqualToString:@"wedge"]) return YES;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ os_log(rdx_capture_log(), "capture_stop fault=ignored"); });
    return NO;
}
/* Whether the development stop fault discards this stop event: completion `attempt`, or
   with attempt 0 the delegate's stop. */
- (BOOL)stopFaultDiscards:(uint32_t)attempt {
    if (!_stopWedged) return NO;
    if (attempt) os_log(rdx_capture_log(), "capture_stop fault=wedge attempt=%u", attempt);
    else os_log(rdx_capture_log(), "capture_stop fault=wedge event=delegate");
    return YES;
}
#endif
- (void)applyConfiguration {
    BOOL cursor = self.showsCursor;
    rdx_capture_size size = self.requestedSize;
    BOOL cursorChange = cursor != self.appliedShowsCursor && self.refusedShowsCursor != cursor;
    BOOL sizeChange = size.width != 0 && !rdx_same_size(size, self.appliedSize) &&
        !rdx_same_size(size, self.refusedSize);
    rdx_app_rect shown = _appShown;
    BOOL shownChange = [self appShownChanges];
    BOOL nv12 = [self streamsNv12];
    BOOL pixelChange = nv12 != self.appliedNv12 && self.refusedNv12 != (int)nv12;
    if (!cursorChange && !sizeChange && !shownChange && !pixelChange) return;
    /* A re-point sets the size itself; what changed meanwhile is applied once it settled. */
    if ([self isRepointing]) return;
    /* Once a stop is requested the value is only stored: an update racing the stop can
       crash replayd and lose the stop's completion. */
    if (_stop.phase != RDX_STOP_IDLE) {
        if (!self.deferredUpdateLogged && !_restarting) os_log(rdx_capture_log(), "capture_update deferred_by_stop");
        self.deferredUpdateLogged = YES;
        return;
    }
    if (self.state.phase != RDX_DESKTOP_RUNNING || !self.stream || !self.configuration ||
        !rdx_capture_stop_update_started(&_stop))
        return;
    if (cursorChange) self.configuration.showsCursor = cursor;
    if (sizeChange) {
        self.configuration.width = size.width;
        self.configuration.height = size.height;
    }
    if (shownChange) self.configuration.sourceRect = [self appLocalRect:shown];
    if (pixelChange) {
        self.configuration.pixelFormat =
            nv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
        if (nv12) self.configuration.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
    }
    SCStream *target = self.stream;
    [target updateConfiguration:self.configuration completionHandler:^(NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            /* The stream was lost or replaced meanwhile: its update is no longer the one the
               stop machine waits for. */
            if (self.stream != target) return;
            if (error) {
                self.configuration.showsCursor = self.appliedShowsCursor;
                self.configuration.width = self.appliedSize.width;
                self.configuration.height = self.appliedSize.height;
                if (cursorChange) self.refusedShowsCursor = cursor;
                if (sizeChange) self.refusedSize = size;
                if (shownChange) {
                    self.configuration.sourceRect = [self appLocalRect:self->_appApplied];
                    self->_appRefused = shown;
                }
                if (pixelChange) {
                    self.configuration.pixelFormat = self.appliedNv12
                        ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
                    if (self.appliedNv12) self.configuration.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
                    self.refusedNv12 = (int)nv12;
                    atomic_store_explicit(&self->_expectedPixelFormat,
                        self.appliedNv12 ? RDX_DESKTOP_PIXELS_NV12 : RDX_DESKTOP_PIXELS_BGRA,
                        memory_order_release);
                }
            } else {
                if (cursorChange) self.appliedShowsCursor = cursor;
                if (sizeChange) self.appliedSize = size;
                if (shownChange) [self appShownApplied:shown];
                if (pixelChange) self.appliedNv12 = nv12;
            }
            [self perform:rdx_capture_stop_update_done(&self->_stop, rdx_capture_now_ms())];
            [self issueRepointUpdate];
            [self applyConfiguration];
        });
    }];
}
- (BOOL)configurationUpdating {
    return _stop.updating;
}
- (void)setCleanup:(uint32_t)cleanup {
    rdx_desktop_capture_state state = self.state;
    state.cleanup = cleanup;
    self.state = state;
}
- (dispatch_source_t)timerAfterMs:(uint64_t)milliseconds handler:(dispatch_block_t)handler {
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
    dispatch_source_set_timer(timer, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(milliseconds * NSEC_PER_MSEC)),
        DISPATCH_TIME_FOREVER, 0);
    dispatch_source_set_event_handler(timer, handler);
    dispatch_resume(timer);
    return timer;
}
- (dispatch_source_t)timerAfter:(int64_t)seconds handler:(dispatch_block_t)handler {
    return [self timerAfterMs:(uint64_t)seconds * 1000 handler:handler];
}
- (void)cancelFirstDeadline {
    if (self.firstFrameDeadline) dispatch_source_cancel(self.firstFrameDeadline);
    self.firstFrameDeadline = nil;
}
- (void)cancelCleanupDeadline {
    if (self.cleanupDeadline) dispatch_source_cancel(self.cleanupDeadline);
    self.cleanupDeadline = nil;
}
- (void)cancelStopTimer {
    if (self.stopTimer) dispatch_source_cancel(self.stopTimer);
    self.stopTimer = nil;
    self.stopTimerMs = 0;
}
- (void)markUncertain {
    /* Capture may never finish: input stops treating the display as the window's. */
    [self stopAppWindow];
    [self setCleanup:RDX_DESKTOP_CLEANUP_UNCERTAIN];
    self.stateCallback(self.context, self.state);
}
/* Covers paths without a running stream, and a start that has not completed yet. */
- (void)armCleanupDeadline {
    [self cancelFirstDeadline];
    if (self.cleanupDeadline) return;
    self.cleanupDeadline = [self timerAfter:3 handler:^{ [self markUncertain]; }];
}
#if !RDX_RELEASE_HOST
/* Stops the tap as soon as capture is to stop, so that no stop of the stream that fails or never
   completes leaves it recording. A tap whose sound stopped during the session, as the closed tap
   says, is reported as such before capture finishes. */
- (void)closeTap {
    [self cancelTapDeadline];
    if (!_tap) return;
    rdx_audio_tap *tap = _tap;
    _tap = NULL;
    _tapClosing = YES;
    rdx_audio_tap_close(tap, ^(int32_t interrupted) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (interrupted) self->_audioSource = RDX_DESKTOP_AUDIO_TAP_INTERRUPTED;
            self->_tapClosing = NO;
            if (!self->_finishWaiting) return;
            self->_finishWaiting = NO;
            [self drainThenFinish];
        });
    });
}
#endif
/* Capture finishes once the tap, when there is one, has stopped handing on sound, and every
   sample already queued for the output queue has been handled. */
- (void)finishAfterDrain {
    atomic_store(&_acceptFrames, false);
#if !RDX_RELEASE_HOST
    [self closeTap];
    if (_tapClosing) {
        _finishWaiting = YES;
        return;
    }
#endif
    [self drainThenFinish];
}
- (void)drainThenFinish {
    dispatch_async(self.outputQueue, ^{
        dispatch_async(self.audioOutputQueue, ^{
            dispatch_async(dispatch_get_main_queue(), ^{
                if (self.state.phase == RDX_DESKTOP_FINISHED) return;
                [self cancelFirstDeadline];
                [self cancelCleanupDeadline];
                [self cancelStopTimer];
                [self cancelLostTimer];
                [self stopAppWindow];
                [self cancelAppEndBackstop];
                self.stream = nil;
                [self setPhase:RDX_DESKTOP_FINISHED];
                [self setCleanup:RDX_DESKTOP_CLEANUP_CONFIRMED];
                rdx_desktop_state_callback callback = self.stateCallback;
                void *context = self.context;
                self.frameCallback = NULL;
                self.pixelCallback = NULL;
                self.pixelContext = NULL;
                self.audioCallback = NULL;
                self.stateCallback = NULL;
                self.context = NULL;
                self.lifetime = nil;
                callback(context, self.state);
            });
        });
    });
}
- (BOOL)removeOutputs {
    NSError *error = nil;
    if (self.audioRegistered &&
        [self.stream removeStreamOutput:self type:SCStreamOutputTypeAudio error:&error])
        self.audioRegistered = NO;
    if (self.screenRegistered &&
        [self.stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:&error])
        self.screenRegistered = NO;
    return !self.audioRegistered && !self.screenRegistered;
}
- (void)removeOutputAndDrain {
#if !RDX_RELEASE_HOST
    [self closeTap];
#endif
    if ([self removeOutputs]) [self finishAfterDrain];
    else [self setCleanup:RDX_DESKTOP_CLEANUP_UNCERTAIN];
}
- (void)issueStop:(uint32_t)attempt {
    BOOL updating = _stop.issued_updating;
    if (attempt == 1) os_log(rdx_capture_log(), "capture_stop issued updating=%d", updating ? 1 : 0);
    else os_log(rdx_capture_log(), "capture_stop issued updating=%d attempt=%u", updating ? 1 : 0, attempt);
    uint64_t issued = _stop.issued_ms;
    SCStream *target = self.stream;
    [target stopCaptureWithCompletionHandler:^(NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            /* A stream replaced by a re-point is no longer the one `_stop` tracks. */
            if (self.stream != target) return;
#if !RDX_RELEASE_HOST
            if ([self stopFaultDiscards:attempt]) return;
#endif
            rdx_stop_domain domain = rdx_stop_domain_of(error);
            long code = error ? (long)error.code : 0;
            os_log(rdx_capture_log(), "capture_stop completed ms=%llu domain=%{public}s code=%ld attempt=%u",
                (unsigned long long)(rdx_capture_now_ms() - issued), rdx_stop_domain_name(domain), code, attempt);
            if (self.state.phase == RDX_DESKTOP_FINISHED) return;
            [self perform:rdx_capture_stop_done(&self->_stop, attempt,
                rdx_capture_stop_classify(domain, code))];
        });
    }];
}
/* Performs one action of the stop machine, then follows its deadline. */
- (void)perform:(uint32_t)actions {
    if (actions & RDX_STOP_ISSUE) [self issueStop:1];
    if (actions & RDX_STOP_REISSUE) [self issueStop:2];
    if (actions & RDX_STOP_REMOVE_OUTPUTS) {
        [self perform:rdx_capture_stop_outputs_removed(&_stop, [self removeOutputs])];
        return;
    }
    if (actions & RDX_STOP_MARK_CONFIRMED) {
        /* The old stream of a re-point's fallback stopped: the new one starts. */
        if (_restarting && self.state.phase == RDX_DESKTOP_RUNNING) [self startRepointStream];
        else [self finishAfterDrain];
    }
    if (actions & RDX_STOP_MARK_UNCERTAIN) [self markUncertain];
    [self followStopDeadline];
}
- (void)followStopDeadline {
    uint64_t deadline = _stop.deadline_ms;
    if (deadline == self.stopTimerMs) return;
    [self cancelStopTimer];
    if (deadline == 0) return;
    uint64_t now = rdx_capture_now_ms();
    self.stopTimerMs = deadline;
    self.stopTimer = [self timerAfterMs:deadline > now ? deadline - now : 0 handler:^{
        if (self.state.phase == RDX_DESKTOP_FINISHED) return;
        uint32_t phase = self->_stop.phase;
        self.stopTimerMs = 0;
        uint32_t actions = rdx_capture_stop_deadline(&self->_stop, rdx_capture_now_ms());
        if (actions && (phase == RDX_STOP_ISSUED || phase == RDX_STOP_REISSUED))
            os_log(rdx_capture_log(), "capture_cleanup_deadline attempt=%u",
                phase == RDX_STOP_ISSUED ? 1u : 2u);
        [self perform:actions];
    }];
}
/* Stops a stream that has started. The stop machine owns the deadlines from here on. */
- (void)stopStream {
    [self setPhase:RDX_DESKTOP_STOPPING];
    [self cancelFirstDeadline];
    [self cancelCleanupDeadline];
#if !RDX_RELEASE_HOST
    _stopWedged = rdx_capture_stop_fault_wedges();
#endif
    [self perform:rdx_capture_stop_requested(&_stop, rdx_capture_now_ms())];
    /* Shows that an update logged just before the stop was waited for, not raced. */
    if (_stop.phase == RDX_STOP_WAITING_FOR_UPDATE) os_log(rdx_capture_log(), "capture_stop waiting_for_update");
}
- (void)end:(uint32_t)outcome {
    uint32_t phase = self.state.phase;
    if (phase == RDX_DESKTOP_FINISHED || phase == RDX_DESKTOP_STOPPING || phase == RDX_DESKTOP_AWAITING_START) return;
    rdx_desktop_capture_state state = self.state;
    state.outcome = outcome;
    self.state = state;
    atomic_store(&_acceptFrames, false);
#if !RDX_RELEASE_HOST
    [self closeTap];
#endif
    [self markAppEnded:RDX_DESKTOP_APP_CAPTURE_FAILED];
    [self cancelFirstDeadline];
    [self abandonRepoint];
    if (phase == RDX_DESKTOP_STARTING) {
        [self setPhase:RDX_DESKTOP_AWAITING_START];
        [self armCleanupDeadline];
    } else if (phase == RDX_DESKTOP_RUNNING && (self.stream || _stop.phase != RDX_STOP_IDLE)) {
        [self stopStream];
    } else {
        [self setPhase:RDX_DESKTOP_STOPPING];
        [self armCleanupDeadline];
        [self removeOutputAndDrain];
    }
}
/* Re-pointing (capture_repoint.h). Main thread, except repointPasses on the output queue. */
- (uint32_t)repointPhase {
    os_unfair_lock_lock(&_repointLock);
    uint32_t phase = _repoint.phase;
    os_unfair_lock_unlock(&_repointLock);
    return phase;
}
- (BOOL)isRepointing {
    uint32_t phase = [self repointPhase];
    return (phase >= RDX_REPOINT_FILTER && phase <= RDX_REPOINT_RESTARTING) ||
        (phase == RDX_REPOINT_SHOWN && !_repointCommitted);
}
/* Whether a complete sample presented at presented_us on the host clock reaches the callbacks.
   Samples after the display's first are counted, with those whose rectangle is another's.
   *owed is the request whose first delivery this sample would be, else 0. */
- (BOOL)repointPasses:(NSDictionary *)info presented:(int64_t)presented_us owed:(uint32_t *)owed {
    BOOL hasRect = NO;
    CGRect screen = CGRectNull;
    if (@available(macOS 13.1, *)) {
        CFDictionaryRef rect = (__bridge CFDictionaryRef)info[SCStreamFrameInfoScreenRect];
        hasRect = rect && CFGetTypeID(rect) == CFDictionaryGetTypeID() &&
            CGRectMakeWithDictionaryRepresentation(rect, &screen);
    }
    os_unfair_lock_lock(&_repointLock);
    uint32_t before = _repoint.phase;
    BOOL passes = rdx_capture_repoint_sample(&_repoint, presented_us);
    if (passes && before == RDX_REPOINT_ARMED) _repointShownMs = rdx_capture_now_ms();
    if (passes && _repoint.phase == RDX_REPOINT_SHOWN) {
        _repointPassed++;
        if (hasRect && !CGRectEqualToRect(CGRectIntegral(screen), CGRectIntegral(_repointBounds)))
            _repointOldAfter++;
    }
    *owed = passes && _repoint.phase == RDX_REPOINT_SHOWN && _repointDeliveredSerial != _repoint.serial ?
        _repoint.serial : 0;
    os_unfair_lock_unlock(&_repointLock);
    return passes;
}
/* The first sample of request `serial` reached the callbacks: the re-point may be shown. */
- (void)repointDelivered:(uint32_t)serial {
    if (!serial) return;
    os_unfair_lock_lock(&_repointLock);
    if (_repoint.serial == serial) _repointDeliveredSerial = serial;
    os_unfair_lock_unlock(&_repointLock);
}
/* The measurement of the previous re-point, once it is replaced or capture stops. */
- (void)logRepointAfter {
    os_unfair_lock_lock(&_repointLock);
    uint32_t passed = _repointPassed, old = _repointOldAfter;
    BOOL shown = _repoint.phase == RDX_REPOINT_SHOWN;
    _repointPassed = 0;
    _repointOldAfter = 0;
    os_unfair_lock_unlock(&_repointLock);
    if (shown) os_log(rdx_capture_log(), "capture_repoint_after samples=%u old_after=%u", passed, old);
}
- (void)cancelRepointTimer {
    if (self.repointTimer) dispatch_source_cancel(self.repointTimer);
    self.repointTimer = nil;
    self.repointTimerMs = 0;
}
- (void)followRepointDeadline {
    os_unfair_lock_lock(&_repointLock);
    uint64_t deadline = _repoint.deadline_ms;
    os_unfair_lock_unlock(&_repointLock);
    if (deadline == self.repointTimerMs) return;
    [self cancelRepointTimer];
    if (deadline == 0) return;
    uint64_t now = rdx_capture_now_ms();
    self.repointTimerMs = deadline;
    self.repointTimer = [self timerAfterMs:deadline > now ? deadline - now : 0 handler:^{
        self.repointTimerMs = 0;
        if (self.state.phase == RDX_DESKTOP_FINISHED) return;
        os_unfair_lock_lock(&self->_repointLock);
        uint32_t action = rdx_capture_repoint_deadline(&self->_repoint, rdx_capture_now_ms());
        uint32_t phase = self->_repoint.phase;
        os_unfair_lock_unlock(&self->_repointLock);
        if (action) os_log(rdx_capture_log(), "capture_repoint fallback=deadline");
        else if (phase == RDX_REPOINT_FAILED) os_log(rdx_capture_log(), "capture_repoint failed=deadline");
        [self performRepoint:action];
    }];
}
/* Capture stops: a re-point in progress cannot finish. */
- (void)abandonRepoint {
    [self logRepointAfter];
    os_unfair_lock_lock(&_repointLock);
    if (rdx_capture_repoint_is_active(&_repoint)) rdx_capture_repoint_fail(&_repoint);
    os_unfair_lock_unlock(&_repointLock);
    _repointWaiting = 0;
    [self cancelRepointTimer];
}
- (uint32_t)repointTo:(uint32_t)display fps:(uint32_t)fps {
    /* One application's window stays on its window's display. */
    if (_appBundle) return RDX_DESKTOP_BUSY;
    uint32_t phase = self.state.phase;
    BOOL running = phase == RDX_DESKTOP_RUNNING && (_stop.phase == RDX_STOP_IDLE || _restarting);
    if (!running && !(phase == RDX_DESKTOP_STARTING && _restarting)) return RDX_DESKTOP_BUSY;
    uint32_t width = 0, height = 0;
    rdx_capture_size size;
    if (!CGDisplayIsOnline(display) || !rdx_desktop_display_pixels(display, &width, &height) ||
        ![self fitWidth:width height:height size:&size])
        return RDX_DESKTOP_INVALID;
    [self logRepointAfter];
    _repointDisplay = display;
    _repointFps = fps;
    _repointSize = size;
    _repointCommitted = NO;
    _repointWaiting = 0;
    BOOL streamRuns = self.stream && phase == RDX_DESKTOP_RUNNING && !_restarting;
    os_unfair_lock_lock(&_repointLock);
    _repointBounds = CGDisplayBounds(display);
    uint32_t action = rdx_capture_repoint_requested(&_repoint, streamRuns, rdx_capture_now_ms(), NULL);
    os_unfair_lock_unlock(&_repointLock);
    [self performRepoint:action];
    return RDX_DESKTOP_OK;
}
- (void)performRepoint:(uint32_t)action {
    if (action & RDX_REPOINT_RESTART) [self restartForRepoint];
    if (action & (RDX_REPOINT_UPDATE_FILTER | RDX_REPOINT_UPDATE_CONFIGURATION)) {
        _repointWaiting = action;
        [self issueRepointUpdate];
    }
    [self followRepointDeadline];
    if (![self isRepointing]) [self applyConfiguration];
}
/* Issues the update that waits, when no other update is in flight and no stop was requested. */
- (void)issueRepointUpdate {
    uint32_t action = _repointWaiting;
    if (!action || !self.stream || !rdx_capture_stop_update_started(&_stop)) return;
    _repointWaiting = 0;
    uint32_t serial = _repoint.serial;
    /* An update of a stream that was lost or replaced meanwhile is not the one the stop
       machine waits for: its completion touches nothing. */
    SCStream *target = self.stream;
    if (action & RDX_REPOINT_UPDATE_FILTER) {
        uint32_t display = _repointDisplay;
        [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:NO
            completionHandler:^(SCShareableContent *content, NSError *error) {
            dispatch_async(dispatch_get_main_queue(), ^{
                if (self.stream != target) return;
                SCDisplay *selected = nil;
                for (SCDisplay *candidate in content.displays) {
                    if (candidate.displayID == display) { selected = candidate; break; }
                }
                if (error || !selected || !self.stream || self->_stop.phase != RDX_STOP_IDLE ||
                    serial != self->_repoint.serial) {
                    [self repointUpdateDone:RDX_REPOINT_UPDATE_FILTER serial:serial ok:NO];
                    return;
                }
                SCContentFilter *filter = rdx_display_filter(selected, content);
                [target updateContentFilter:filter completionHandler:^(NSError *updateError) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        if (self.stream != target) return;
                        [self repointUpdateDone:RDX_REPOINT_UPDATE_FILTER serial:serial ok:updateError == nil];
                    });
                }];
            });
        }];
        return;
    }
    rdx_capture_size applied = self.appliedSize;
    CMTime interval = self.configuration.minimumFrameInterval;
    self.configuration.width = _repointSize.width;
    self.configuration.height = _repointSize.height;
    self.configuration.minimumFrameInterval = CMTimeMake(1, (int32_t)_repointFps);
    [target updateConfiguration:self.configuration completionHandler:^(NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (self.stream != target) return;
            if (error) {
                self.configuration.width = applied.width;
                self.configuration.height = applied.height;
                self.configuration.minimumFrameInterval = interval;
            } else if (serial == self->_repoint.serial) {
                self.appliedSize = self->_repointSize;
                self.captureRate = self->_repointFps;
            }
            [self repointUpdateDone:RDX_REPOINT_UPDATE_CONFIGURATION serial:serial ok:error == nil];
        });
    }];
}
- (void)repointUpdateDone:(uint32_t)update serial:(uint32_t)serial ok:(BOOL)ok {
    [self perform:rdx_capture_stop_update_done(&_stop, rdx_capture_now_ms())];
    if (self.state.phase == RDX_DESKTOP_FINISHED) return;
    /* The fallback's stop waited for this update: the restart goes on from that stop. */
    if (_restarting) return;
    if (_stop.phase != RDX_STOP_IDLE) {
        [self abandonRepoint];
        return;
    }
    uint64_t now = rdx_capture_now_ms();
    os_unfair_lock_lock(&_repointLock);
    uint32_t action = update == RDX_REPOINT_UPDATE_FILTER ?
        rdx_capture_repoint_filter_done(&_repoint, serial, ok, now) :
        rdx_capture_repoint_configuration_done(&_repoint, serial, ok, rdx_desktop_host_time_us(), now);
    os_unfair_lock_unlock(&_repointLock);
    if (action & RDX_REPOINT_RESTART)
        os_log(rdx_capture_log(), "capture_repoint fallback=%{public}s",
            update == RDX_REPOINT_UPDATE_FILTER ? "filter" : "configuration");
    /* A newer request may wait for this update's turn of the gate. */
    [self issueRepointUpdate];
    [self performRepoint:action];
}
/* The fallback: the old stream stops through the stop machine and a new one starts for the
   newest request's display. A request meanwhile only replaces the display. */
- (void)restartForRepoint {
    if (_restarting) return;
    _restarting = YES;
    _repointWaiting = 0;
    if (!self.stream) {
        [self startRepointStream];
        return;
    }
    [self perform:rdx_capture_stop_requested(&_stop, rdx_capture_now_ms())];
}
- (void)startRepointStream {
    [self cancelStopTimer];
    _stop = (rdx_capture_stop){0};
    self.stream = nil;
    self.deferredUpdateLogged = NO;
    [self setPhase:RDX_DESKTOP_STARTING];
    uint32_t serial = _repoint.serial;
    uint32_t display = _repointDisplay;
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *content, NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            SCDisplay *selected = nil;
            for (SCDisplay *candidate in content.displays) {
                if (candidate.displayID == display) { selected = candidate; break; }
            }
            if (error || !selected || ![self startStreamFor:selected content:content serial:serial])
                [self repointStartFailed:serial];
        });
    }];
}
- (BOOL)startStreamFor:(SCDisplay *)display content:(SCShareableContent *)content serial:(uint32_t)serial {
    if (self.state.phase != RDX_DESKTOP_STARTING) return NO;
    SCStreamConfiguration *configuration = self.configuration;
    configuration.width = _repointSize.width;
    configuration.height = _repointSize.height;
    configuration.minimumFrameInterval = CMTimeMake(1, (int32_t)_repointFps);
    configuration.showsCursor = self.showsCursor;
    rdx_capture_size size = _repointSize;
    uint32_t fps = _repointFps;
    SCContentFilter *filter = rdx_display_filter(display, content);
    SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:configuration delegate:self];
    NSError *outputError = nil;
    if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:self.outputQueue
            error:&outputError]) return NO;
    BOOL screenAudio = [self screenCaptureGivesSound];
    if (screenAudio && ![stream addStreamOutput:self type:SCStreamOutputTypeAudio
            sampleHandlerQueue:self.audioOutputQueue error:&outputError]) {
        [stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:&outputError];
        return NO;
    }
    self.stream = stream;
    self.screenRegistered = YES;
    self.audioRegistered = screenAudio;
    self.appliedShowsCursor = self.showsCursor;
    [stream startCaptureWithCompletionHandler:^(NSError *startError) {
        dispatch_async(dispatch_get_main_queue(), ^{
            self->_restarting = NO;
            if (startError) {
                os_log(rdx_capture_log(), "capture_repoint failed=start");
                os_unfair_lock_lock(&self->_repointLock);
                rdx_capture_repoint_started(&self->_repoint, serial, false, 0);
                os_unfair_lock_unlock(&self->_repointLock);
                if (self.state.phase == RDX_DESKTOP_STARTING) {
                    rdx_desktop_capture_state state = self.state;
                    state.outcome = RDX_DESKTOP_FAILED;
                    self.state = state;
                }
                atomic_store(&self->_acceptFrames, false);
                [self setPhase:RDX_DESKTOP_STOPPING];
                [self armCleanupDeadline];
                [self removeOutputAndDrain];
                return;
            }
            if (self.state.phase == RDX_DESKTOP_AWAITING_START) {
                [self stopStream];
                return;
            }
            [self setPhase:RDX_DESKTOP_RUNNING];
            self.appliedSize = size;
            self.captureRate = fps;
            uint64_t now = rdx_capture_now_ms();
            os_unfair_lock_lock(&self->_repointLock);
            rdx_capture_repoint_started(&self->_repoint, serial, true, rdx_desktop_host_time_us());
            /* A request that came while the stream started goes on through the running stream. */
            uint32_t action = 0;
            if (self->_repoint.serial != serial && self->_repoint.phase == RDX_REPOINT_RESTARTING)
                action = rdx_capture_repoint_requested(&self->_repoint, true, now, NULL);
            os_unfair_lock_unlock(&self->_repointLock);
            [self performRepoint:action];
        });
    }];
    return YES;
}
/* No new stream could be made for the display: capture keeps no stream and waits for a newer
   request, as after a lost stream, unless it was stopped meanwhile. */
- (void)repointStartFailed:(uint32_t)serial {
    _restarting = NO;
    os_log(rdx_capture_log(), "capture_repoint failed=start");
    os_unfair_lock_lock(&_repointLock);
    rdx_capture_repoint_started(&_repoint, serial, false, 0);
    if (_repoint.phase == RDX_REPOINT_RESTARTING) rdx_capture_repoint_fail(&_repoint);
    os_unfair_lock_unlock(&_repointLock);
    [self cancelRepointTimer];
    if (self.state.phase == RDX_DESKTOP_STARTING) {
        [self setPhase:RDX_DESKTOP_RUNNING];
        [self awaitRepointRequest];
        return;
    }
    if (self.state.phase == RDX_DESKTOP_AWAITING_START) {
        [self setPhase:RDX_DESKTOP_STOPPING];
        [self armCleanupDeadline];
        [self removeOutputAndDrain];
    }
}
/* The stream stopped by itself with `code` of `domain`. When its display went away, a capture
   that follows displays waits for a re-point, which a request in progress goes on to by the
   fallback, and ends when none comes in time. Any other loss is not waited past. */
- (BOOL)streamLostWith:(rdx_stop_domain)domain code:(long)code {
    BOOL waits = rdx_capture_repoint_loss_waits(domain == RDX_STOP_DOMAIN_STREAM, code,
        rdx_display_gone(self.geometry.display_id));
    if (!waits || !_followsDisplays || self.state.phase != RDX_DESKTOP_RUNNING || _restarting ||
        _stop.phase != RDX_STOP_IDLE || ![self removeOutputs])
        return NO;
    self.stream = nil;
    os_log(rdx_capture_log(), "capture_stream_lost");
    os_unfair_lock_lock(&_repointLock);
    uint32_t action = rdx_capture_repoint_stream_lost(&_repoint, rdx_capture_now_ms());
    os_unfair_lock_unlock(&_repointLock);
    if (!action) [self awaitRepointRequest];
    [self performRepoint:action];
    return YES;
}
- (void)cancelLostTimer {
    if (self.lostTimer) dispatch_source_cancel(self.lostTimer);
    self.lostTimer = nil;
}
/* Capture has no stream: it ends unless a re-point request comes within the gate's wait. */
- (void)awaitRepointRequest {
    uint64_t now = rdx_capture_now_ms();
    BOOL remains = !rdx_no_display_to_show();
    os_unfair_lock_lock(&_repointLock);
    rdx_capture_repoint_await_request(&_repoint, remains, now);
    uint64_t deadline = _repoint.lost_deadline_ms;
    os_unfair_lock_unlock(&_repointLock);
    [self cancelLostTimer];
    self.lostTimer = [self timerAfterMs:deadline - now handler:^{
        [self cancelLostTimer];
        if (self.state.phase != RDX_DESKTOP_RUNNING || self.stream || self->_restarting) return;
        os_unfair_lock_lock(&self->_repointLock);
        BOOL expired = rdx_capture_repoint_lost_expired(&self->_repoint, rdx_capture_now_ms());
        os_unfair_lock_unlock(&self->_repointLock);
        if (!expired) return;
        os_log(rdx_capture_log(), "capture_stream_lost ended=no_repoint");
        [self end:RDX_DESKTOP_FAILED];
    }];
}
/* How the newest re-point stands; the display's geometry is taken at a new revision the first
   time after its first sample passed. */
- (uint32_t)repointState:(rdx_desktop_geometry *)geometry {
    os_unfair_lock_lock(&_repointLock);
    uint32_t phase = _repoint.phase;
    BOOL delivered = _repointDeliveredSerial == _repoint.serial;
    os_unfair_lock_unlock(&_repointLock);
    if (phase == RDX_REPOINT_NONE) return RDX_DESKTOP_REPOINT_NONE;
    if (phase == RDX_REPOINT_FAILED) return RDX_DESKTOP_REPOINT_FAILED;
    /* Shown once the display's first sample reached the callbacks, so the encoder holds it. */
    if (phase != RDX_REPOINT_SHOWN || !delivered) return RDX_DESKTOP_REPOINT_PENDING;
    if (!_repointCommitted) {
        rdx_desktop_geometry taken;
        if (!rdx_display_geometry_of(_repointDisplay, &taken)) {
            os_unfair_lock_lock(&_repointLock);
            rdx_capture_repoint_fail(&_repoint);
            os_unfair_lock_unlock(&_repointLock);
            os_log(rdx_capture_log(), "capture_repoint failed=geometry");
            return RDX_DESKTOP_REPOINT_FAILED;
        }
        self.geometry = taken;
        _repointCommitted = YES;
        rdx_capture_size size;
        if ([self fitViewport:&size]) {
            self.requestedSize = size;
            self.refusedSize = (rdx_capture_size){0, 0};
        }
        os_unfair_lock_lock(&_repointLock);
        uint64_t shownMs = _repointShownMs;
        uint64_t requestedMs = _repoint.requested_ms;
        uint32_t path = _repoint.path, dropped = _repoint.dropped_before;
        os_unfair_lock_unlock(&_repointLock);
        os_log(rdx_capture_log(), "capture_repoint path=%{public}s ms=%llu dropped_before=%u",
            path == RDX_REPOINT_PATH_FILTER ? "filter" : "restart",
            (unsigned long long)(shownMs > requestedMs ? shownMs - requestedMs : 0), dropped);
        [self cancelRepointTimer];
        [self applyConfiguration];
    }
    *geometry = self.geometry;
    return RDX_DESKTOP_REPOINT_SHOWN;
}
- (uint32_t)displayShown {
    uint32_t phase = self.state.phase;
    BOOL live = phase == RDX_DESKTOP_RUNNING || (phase == RDX_DESKTOP_STARTING && _restarting);
    return _hasRun && live ? self.geometry.display_id : 0;
}
- (void)followDisplays {
    _followsDisplays = YES;
}
- (rdx_latency_summary)deliveryAge {
    return rdx_latency_summarize(&_deliveryAge);
}
- (rdx_latency_summary)deliveryEarly {
    return rdx_latency_summarize(&_deliveryEarly);
}
/* A sample presented at `presented_us` reached the output handler at `arrived_us`. The stamp is the time the window
   server shows the frame, which can still lie ahead when the frame arrives. Output queue. */
- (void)recordDelivery:(int64_t)arrived_us presented:(int64_t)presented_us {
    if (presented_us <= 0 || arrived_us <= 0) return;
    rdx_latency_record(&_deliveryAge, arrived_us - presented_us);
    if (presented_us > arrived_us) rdx_latency_record(&_deliveryEarly, presented_us - arrived_us);
}
/* The stream delivers 420v: asked for, and a pixel callback to take it (rdx_desktop_capture_set_pixel_format). */
- (BOOL)streamsNv12 {
    return self.pixelFormat == RDX_DESKTOP_PIXELS_NV12 && self.pixelCallback != NULL;
}
/* The Direct encoder holds up to two buffers besides the stream's own. */
- (NSInteger)queueDepth {
    return self.pixelCallback ? 4 : 3;
}
- (void)begin {
    self.lifetime = self;
    [self setPhase:RDX_DESKTOP_ENUMERATING];
    if (!CGPreflightScreenCaptureAccess()) {
        [self end:RDX_DESKTOP_UNAVAILABLE];
        return;
    }
    if (_appBundle) {
        [self openAppWindow];
        return;
    }
    self.firstFrameDeadline = [self timerAfter:8 handler:^{ [self end:RDX_DESKTOP_FIRST_FRAME_TIMEOUT]; }];
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *content, NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (self.state.phase != RDX_DESKTOP_ENUMERATING) return;
            SCDisplay *selected = nil;
            for (SCDisplay *display in content.displays) {
                if (display.displayID == CGMainDisplayID()) { selected = display; break; }
            }
            if (error || !selected) { [self end:RDX_DESKTOP_UNAVAILABLE]; return; }
            [self prepareStreamOf:selected content:content];
        });
    }];
}
/* The stream's geometry, size and configuration for the display, then its sound. Main thread, while ENUMERATING. */
- (void)prepareStreamOf:(SCDisplay *)selected content:(SCShareableContent *)content {
    _preparedContent = content;
    rdx_desktop_geometry geometry;
    if (!rdx_display_geometry_from_display(selected, &geometry)) {
        [self end:RDX_DESKTOP_UNAVAILABLE]; return;
    }
    self.geometry = geometry;
    if (_appBundle && ![self takeAppShown]) {
        [self end:RDX_DESKTOP_UNAVAILABLE]; return;
    }
    rdx_capture_size size;
    if (![self fitViewport:&size]) {
        [self end:RDX_DESKTOP_UNAVAILABLE]; return;
    }
    self.requestedSize = size;
    self.appliedSize = size;
    SCStreamConfiguration *configuration = [[SCStreamConfiguration alloc] init];
    configuration.width = size.width;
    configuration.height = size.height;
    /* 420v is sRGB through the BT.709 matrix, which the Direct encoder's colour tags say (docs/direct.md §8.1). The
       matrix strings of ScreenCaptureKit are CoreVideo's. */
    BOOL nv12 = [self streamsNv12];
    configuration.pixelFormat = nv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
    configuration.colorSpaceName = kCGColorSpaceSRGB;
    if (nv12) configuration.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
    self.appliedNv12 = nv12;
    self.refusedNv12 = -1;
    configuration.minimumFrameInterval = CMTimeMake(1,
        (int32_t)(self.captureRate ? self.captureRate : self.config.fps));
    configuration.queueDepth = [self queueDepth];
    configuration.showsCursor = self.showsCursor;
    if (_appBundle) {
        configuration.sourceRect = [self appLocalRect:_appShown];
        _appApplied = _appShown;
    }
    self.appliedShowsCursor = self.showsCursor;
    self.configuration = configuration;
    [self chooseSoundFor:selected];
}
/* Whether ScreenCaptureKit's stream carries the capture's sound. Main thread. */
- (BOOL)screenCaptureGivesSound {
    return self.audioCallback != NULL && _audioSource == RDX_DESKTOP_AUDIO_SCREEN_CAPTURE;
}
/* The tap when it was asked for and starts in time, otherwise ScreenCaptureKit's sound; then
   the stream. Main thread, while ENUMERATING. */
- (void)chooseSoundFor:(SCDisplay *)display {
#if !RDX_RELEASE_HOST
    if (self.audioCallback && _audioRequest == RDX_DESKTOP_AUDIO_TAP) {
        [self startTapFor:display];
        return;
    }
#endif
    if (self.audioCallback) os_log(rdx_capture_log(), "audio_capture source=screencapturekit reason=not_requested status=0");
    [self startStreamOf:display tap:NO];
}
/* One application's window (app_window.h, app_window_rules.h). How long capture waits for the application to open
   and for its first window, how often it looks for one meanwhile, how often it reads the window's frame while the
   stream runs, and how long an ended window's capture waits to be stopped. */
static const uint64_t RDX_APP_WINDOW_WAIT_MS = 10000;
static const uint64_t RDX_APP_WINDOW_END_STOP_MS = 5000;
static const uint64_t RDX_APP_WINDOW_RETRY_MS = 250;
static const uint64_t RDX_APP_WINDOW_POLL_MS = 250;
/* How many times one viewer box is asked for while Accessibility shows no window with the window's frame. */
static const uint32_t RDX_APP_WINDOW_RESIZE_TRIES = 3;
static BOOL rdx_app_same_rect(rdx_app_rect left, rdx_app_rect right) {
    return left.x == right.x && left.y == right.y && left.width == right.width && left.height == right.height;
}
static rdx_app_rect rdx_app_rect_of(CGRect rect) {
    return (rdx_app_rect){rect.origin.x, rect.origin.y, rect.size.width, rect.size.height};
}
/* The display's pixels per point; 0 before the display is known. */
- (double)displayScale {
    rdx_desktop_geometry geometry = self.geometry;
    return geometry.width > 0 ? (double)geometry.pixel_width / geometry.width : 0;
}
- (rdx_app_rect)displayRect {
    rdx_desktop_geometry geometry = self.geometry;
    return (rdx_app_rect){geometry.x, geometry.y, geometry.width, geometry.height};
}
/* The part of the display that a window may use: its visible frame, which leaves out the menu bar and a shown Dock,
   in global points (Cocoa's frames grow up from the primary screen's bottom-left). The Dock's icons are not in the
   window list, which holds one window the size of the display for it, so this is the only place that says where the
   Dock is. The display's own rect when no screen has the capture's display or its visible frame is unusable. Main
   thread. */
- (rdx_app_rect)usableRect {
    rdx_app_rect display = [self displayRect];
    NSScreen *primary = NSScreen.screens.firstObject;
    for (NSScreen *screen in NSScreen.screens) {
        NSNumber *number = screen.deviceDescription[@"NSScreenNumber"];
        if (![number isKindOfClass:NSNumber.class] || number.unsignedIntValue != self.geometry.display_id) continue;
        NSRect visible = screen.visibleFrame;
        rdx_app_rect usable = {visible.origin.x, NSMaxY(primary.frame) - NSMaxY(visible), visible.size.width,
            visible.size.height}, local, shown;
        return primary && rdx_app_window_source(usable, display, &local, &shown) ? shown : display;
    }
    return display;
}
/* A shown part in global points as the stream's sourceRect, from the display's top-left. */
- (CGRect)appLocalRect:(rdx_app_rect)shown {
    rdx_desktop_geometry geometry = self.geometry;
    return CGRectMake(shown.x - geometry.x, shown.y - geometry.y, shown.width, shown.height);
}
/* The part of the window's frame on the display becomes the part to show. NO when too little of it is on the
   display, which keeps the part shown before. */
- (BOOL)takeAppShown {
    rdx_app_rect local, shown;
    if (!rdx_app_window_source(rdx_app_rect_of(_appFrame), [self displayRect], &local, &shown)) return NO;
    _appShown = shown;
    return YES;
}
- (BOOL)appShownChanges {
    return _appBundle && !rdx_app_same_rect(_appShown, _appApplied) && !rdx_app_same_rect(_appShown, _appRefused);
}
/* The stream runs with the part: input maps onto it from here on, and the viewer is told its size. */
- (void)appShownApplied:(rdx_app_rect)shown {
    _appApplied = shown;
    rdx_app_window_publish((__bridge const void *)self, _appPid, _appWindow, self.geometry.display_id, shown);
    [self reportApp];
}
/* The state the viewer is told, at a new revision when it changed. Nothing once the window ended. */
- (void)reportApp {
    if (_appState.phase == RDX_DESKTOP_APP_ENDED) return;
    rdx_desktop_app_state next = _appState;
    BOOL isShown = self.state.phase == RDX_DESKTOP_RUNNING && _appApplied.width > 0;
    next.phase = isShown ? RDX_DESKTOP_APP_SHOWN : RDX_DESKTOP_APP_OPENING;
    next.width_pt = isShown ? (uint32_t)lround(_appApplied.width) : 0;
    next.height_pt = isShown ? (uint32_t)lround(_appApplied.height) : 0;
    next.scale_percent = isShown ? (uint32_t)lround([self displayScale] * 100) : 0;
    rdx_app_window_copy_utf8(_appTitle, next.title, sizeof(next.title));
    if (_appState.revision != 0 && memcmp(&next, &_appState, sizeof(next)) == 0) return;
    next.revision = _appState.revision + 1;
    _appState = next;
}
/* The window of an application's capture ended for `reason`, once: it is not read again, pointer events that reach it
   are dropped until capture finishes, and the viewer is told why. NO when there is no such window or it had ended. */
- (BOOL)markAppEnded:(uint32_t)reason {
    if (!_appBundle || _appState.phase == RDX_DESKTOP_APP_ENDED) return NO;
    static const char *words[] = {"", "window_closed", "app_quit", "open_failed", "no_window", "capture_failed"};
    os_log(rdx_capture_log(), "capture_app_window ended=%{public}s", reason < 6 ? words[reason] : "other");
    [self closeAppWindow];
    _appState.phase = RDX_DESKTOP_APP_ENDED;
    _appState.reason = reason;
    _appState.revision++;
    return YES;
}
/* The window ended while capture runs on: the session then stops capture, and one that does not within
   RDX_APP_WINDOW_END_STOP_MS ends it as failed. */
- (void)appEnded:(uint32_t)reason {
    if (![self markAppEnded:reason]) return;
    [self cancelFirstDeadline];
    _appEndBackstop = [self timerAfterMs:RDX_APP_WINDOW_END_STOP_MS handler:^{
        os_log(rdx_capture_log(), "capture_app_window ended_unstopped");
        [self end:RDX_DESKTOP_FAILED];
    }];
}
/* Launches or activates the application, then waits for its window, each within RDX_APP_WINDOW_WAIT_MS of the
   request. Main thread, while ENUMERATING. */
- (void)openAppWindow {
    os_log(rdx_capture_log(), "capture_app_window requested");
    [self reportApp];
    uint64_t started = rdx_capture_now_ms();
    /* Launch Services, or the look for the window, may never answer; the window then ends as one that never came. */
    self.firstFrameDeadline = [self timerAfterMs:RDX_APP_WINDOW_WAIT_MS handler:^{
        [self appEnded:self->_appPid <= 0 ? RDX_DESKTOP_APP_OPEN_FAILED : RDX_DESKTOP_APP_NO_WINDOW];
    }];
    rdx_app_window_open(_appBundle, ^(pid_t process_id) {
        if (self.state.phase != RDX_DESKTOP_ENUMERATING || self->_appState.phase == RDX_DESKTOP_APP_ENDED) return;
        if (process_id <= 0) {
            [self appEnded:RDX_DESKTOP_APP_OPEN_FAILED];
            return;
        }
        self->_appPid = process_id;
        [self findAppWindowSince:started];
    });
}
/* Looks for the application's first normal window until RDX_APP_WINDOW_WAIT_MS after `started`; capture is of
   that window's display, and the first-frame deadline runs from when it was found. */
- (void)findAppWindowSince:(uint64_t)started {
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
        completionHandler:^(SCShareableContent *content, NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (self.state.phase != RDX_DESKTOP_ENUMERATING || self->_appState.phase == RDX_DESKTOP_APP_ENDED)
                return;
            SCWindow *window = error ? nil : rdx_app_window_pick(content, self->_appPid);
            SCDisplay *display = window ? rdx_app_window_display(content, window.frame) : nil;
            uint64_t now = rdx_capture_now_ms();
            if (!display) {
                if (now - started >= RDX_APP_WINDOW_WAIT_MS) {
                    [self appEnded:RDX_DESKTOP_APP_NO_WINDOW];
                    return;
                }
                dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(RDX_APP_WINDOW_RETRY_MS * NSEC_PER_MSEC)),
                    dispatch_get_main_queue(), ^{
                    if (self.state.phase == RDX_DESKTOP_ENUMERATING &&
                        self->_appState.phase != RDX_DESKTOP_APP_ENDED) [self findAppWindowSince:started];
                });
                return;
            }
            self->_appWindow = window.windowID;
            self->_appOwner = window.owningApplication;
            self->_appFrame = window.frame;
            self->_appTitle = window.title;
            os_log(rdx_capture_log(), "capture_app_window found ms=%llu", (unsigned long long)(now - started));
            [self cancelFirstDeadline];
            /* A window with no frame in time ends as one that could not be captured, and the session is told so
               before capture ends. */
            self.firstFrameDeadline = [self timerAfter:8 handler:^{
                [self appEnded:RDX_DESKTOP_APP_CAPTURE_FAILED];
            }];
            [self prepareStreamOf:display content:content];
        });
    }];
}
/* The stream runs: input maps onto the window, its frame is followed, and it takes the size the viewer asks for. */
- (void)appWindowRuns {
    [self appShownApplied:_appApplied];
    if (!_appPoll) {
        _appPoll = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
        dispatch_source_set_timer(_appPoll, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(RDX_APP_WINDOW_POLL_MS * NSEC_PER_MSEC)),
            RDX_APP_WINDOW_POLL_MS * NSEC_PER_MSEC, 20 * NSEC_PER_MSEC);
        dispatch_source_set_event_handler(_appPoll, ^{ [self pollAppWindow]; });
        dispatch_resume(_appPoll);
    }
    [self pollAppWindow];
    [self followAskedSize];
}
/* Whether a mouse button is held down, by this host's input or the owner's. */
static BOOL rdx_mouse_button_down(void) {
    for (CGMouseButton button = kCGMouseButtonLeft; button <= kCGMouseButtonCenter; button++)
        if (CGEventSourceButtonState(kCGEventSourceStateCombinedSessionState, button)) return YES;
    return NO;
}
/* Where pointer events may land is set from each read of the window's frame, before anything else: the part of the
   window inside the display's usable area, and nowhere when the read fails, the window is off screen or off the
   display, or capture is stopping. A window that moved or was resized is then shown where it is now, at its new
   size, through the one configuration update at a time, and a new title is reported; a window that no longer exists
   ends, as closed or as its application's quit. A window left partly outside the usable area is moved back. */
- (void)pollAppWindow {
    rdx_app_rect reach = {0, 0, 0, 0};
    if (self.state.phase != RDX_DESKTOP_RUNNING) {
        rdx_app_window_reach_at((__bridge const void *)self, reach);
        return;
    }
    CGRect frame = CGRectNull;
    BOOL onScreen = NO;
    NSString *title = nil;
    int32_t read = rdx_app_window_frame(_appWindow, &frame, &onScreen, &title);
    rdx_app_rect usable = [self usableRect];
    BOOL isReachable = read == 1 && rdx_app_window_reach(rdx_app_rect_of(frame), usable, onScreen, &reach);
    rdx_app_window_reach_at((__bridge const void *)self, reach);
    if (_stop.phase != RDX_STOP_IDLE) return;
    if (read == 0) {
        [self appEnded:rdx_app_window_quit(_appPid) ? RDX_DESKTOP_APP_QUIT : RDX_DESKTOP_APP_WINDOW_CLOSED];
        return;
    }
    if (read == 1 && !(title == _appTitle || [title isEqualToString:_appTitle])) {
        _appTitle = title;
        [self reportApp];
    }
    if (_appResizeAgain) {
        _appResizeAgain = NO;
        [self askAppResize];
    }
    if (isReachable) [self followAppPlacement:frame usable:usable];
    if (read < 0 || CGRectEqualToRect(frame, _appFrame)) return;
    _appFrame = frame;
    if (![self takeAppShown]) return;
    rdx_capture_size size;
    if ([self fitViewport:&size] && !rdx_same_size(size, self.requestedSize)) {
        self.requestedSize = size;
        self.refusedSize = (rdx_capture_size){0, 0};
    }
    [self applyConfiguration];
}
/* A window that has part of it outside the usable area, where the Dock and the menu bar take its clicks, is moved
   back into it once the buttons are up, so the owner can drag it there but not leave it. It is tried once for each
   move of the window (and once for its first frame), so a window that the application will not move is not asked
   every poll. A window with nothing left on the display is not followed (see the limits in docs/macos-host.md). */
- (void)followAppPlacement:(CGRect)frame usable:(rdx_app_rect)usable {
    BOOL isFirstRead = !_appPlaceChecked;
    _appPlaceChecked = YES;
    if ((isFirstRead || !CGRectEqualToRect(frame, _appFrame)) && !rdx_app_rect_within(rdx_app_rect_of(frame), usable))
        _appPlaceDue = YES;
    if (!_appPlaceDue || rdx_mouse_button_down()) return;
    _appPlaceDue = NO;
    _appResizeTries = 0;
    _appResizeAgain = NO;
    if (_appAskedWidth != 0 && _appAskedHeight != 0) {
        [self askAppResize];
        return;
    }
    /* Only a move: the window keeps its size. A refusal is not reported: the window is left where it is. */
    rdx_app_window_resize(_appPid, _appWindow, usable, (uint32_t)lround(frame.size.width),
        (uint32_t)lround(frame.size.height), ^(rdx_app_resize_result result) { (void)result; });
}
/* Sizes the window to the size in points the viewer asks for, once for each size. Without Accessibility's consent
   the window keeps its size and capture scales it into the viewer's box, as it does a display; that is logged once. */
- (void)followAskedSize {
    uint32_t width = _appAskWidth, height = _appAskHeight;
    if (!_appWindow || self.state.phase != RDX_DESKTOP_RUNNING || _appState.phase == RDX_DESKTOP_APP_ENDED ||
        width == 0 || height == 0 || (width == _appAskedWidth && height == _appAskedHeight)) return;
    _appAskedWidth = width;
    _appAskedHeight = height;
    _appResizeTries = 0;
    _appResizeAgain = NO;
    [self askAppResize];
}
- (void)askAppSize:(uint32_t)width height:(uint32_t)height {
    _appAskWidth = width;
    _appAskHeight = height;
    [self followAskedSize];
}
/* Asks for the last size. Only the latest of the asks waiting to run runs; one that found no window with the
   window's frame (it moved meanwhile) is asked again from the poll, up to RDX_APP_WINDOW_RESIZE_TRIES times a size. */
- (void)askAppResize {
    uint32_t width = _appAskedWidth, height = _appAskedHeight;
    _appResizeTries++;
    rdx_app_window_resize(_appPid, _appWindow, [self usableRect], width, height,
        ^(rdx_app_resize_result result) {
        if (result == RDX_APP_RESIZE_REFUSED) {
            if (self->_appResizeRefused) return;
            self->_appResizeRefused = YES;
            os_log(rdx_capture_log(), "capture_app_window resize=refused fallback=scale");
            return;
        }
        if (result != RDX_APP_RESIZE_NO_WINDOW || width != self->_appAskedWidth || height != self->_appAskedHeight)
            return;
        if (self->_appResizeTries < RDX_APP_WINDOW_RESIZE_TRIES) {
            self->_appResizeAgain = YES;
            return;
        }
        if (self->_appResizeNoWindow) return;
        self->_appResizeNoWindow = YES;
        os_log(rdx_capture_log(), "capture_app_window resize=no_window fallback=scale");
    });
}
/* Capture stops, or the window ended: input no longer maps onto the window and its frame is not read again. */
/* The window is not read again and pointer events that reach it land nowhere, while capture is still to finish:
   withdrawing the window would post them over the whole display. */
- (void)closeAppWindow {
    if (_appPoll) dispatch_source_cancel(_appPoll);
    _appPoll = nil;
    rdx_app_window_reach_at((__bridge const void *)self, (rdx_app_rect){0, 0, 0, 0});
}
/* Capture finished, or may never: input no longer maps onto the window. */
- (void)stopAppWindow {
    [self closeAppWindow];
    rdx_app_window_withdraw((__bridge const void *)self);
}
- (void)cancelAppEndBackstop {
    if (_appEndBackstop) dispatch_source_cancel(_appEndBackstop);
    _appEndBackstop = nil;
}
#if !RDX_RELEASE_HOST
static void rdx_capture_tap_sink(void *context, const int16_t *samples, size_t sample_count,
    int64_t timestamp_us) {
    RDXDesktopCapture *capture = (__bridge RDXDesktopCapture *)context;
    [capture handTapSound:samples count:sample_count timestamp:timestamp_us];
}
/* On the tap's queue. Capture finishes only after the tap stopped calling here. */
- (void)handTapSound:(const int16_t *)samples count:(size_t)count timestamp:(int64_t)timestamp_us {
    if (!atomic_load(&_acceptFrames)) return;
    rdx_desktop_audio_callback callback = self.audioCallback;
    if (callback) callback(self.context, samples, count, timestamp_us);
}
- (void)cancelTapDeadline {
    if (self.tapDeadline) dispatch_source_cancel(self.tapDeadline);
    self.tapDeadline = nil;
}
/* Core Audio sets a tap up off the main thread; macOS may hold the first start while it asks
   for the permission, so capture waits for it RDX_TAP_START_WAIT_MS at most and then goes on
   with ScreenCaptureKit's sound. */
- (void)startTapFor:(SCDisplay *)display {
    self.tapDeadline = [self timerAfterMs:RDX_TAP_START_WAIT_MS handler:^{
        [self cancelTapDeadline];
        if (self->_tapDecided || self.state.phase != RDX_DESKTOP_ENUMERATING) return;
        self->_tapDecided = YES;
        os_log(rdx_capture_log(), "audio_capture source=screencapturekit reason=%{public}s status=0",
            rdx_audio_tap_reason(RDX_AUDIO_TAP_TIMEOUT));
        [self startStreamOf:display tap:NO];
    }];
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        rdx_audio_tap *tap = NULL;
        int32_t status = 0;
        uint32_t result = rdx_audio_tap_start(rdx_capture_tap_sink, (__bridge void *)self, &tap, &status);
        dispatch_async(dispatch_get_main_queue(), ^{
            [self tapStarted:tap result:result status:status display:display];
        });
    });
}
- (void)tapStarted:(rdx_audio_tap *)tap result:(uint32_t)result status:(int32_t)status
    display:(SCDisplay *)display {
    if (_tapDecided || self.state.phase != RDX_DESKTOP_ENUMERATING) {
        /* Too late: capture went on with ScreenCaptureKit's sound, or ended meanwhile. */
        if (tap) os_log(rdx_capture_log(), "audio_capture tap_late");
        rdx_audio_tap_close(tap, NULL);
        return;
    }
    _tapDecided = YES;
    [self cancelTapDeadline];
    if (result != RDX_AUDIO_TAP_STARTED) {
        os_log(rdx_capture_log(), "audio_capture source=screencapturekit reason=%{public}s status=%d",
            rdx_audio_tap_reason(result), status);
        [self startStreamOf:display tap:NO];
        return;
    }
    _tap = tap;
    os_log(rdx_capture_log(), "audio_capture source=tap");
    [self startStreamOf:display tap:YES];
}
#endif
- (void)startStreamOf:(SCDisplay *)display tap:(BOOL)tap {
    _audioSource = !self.audioCallback ? RDX_DESKTOP_AUDIO_NONE :
        tap ? RDX_DESKTOP_AUDIO_TAP : RDX_DESKTOP_AUDIO_SCREEN_CAPTURE;
    BOOL screenAudio = [self screenCaptureGivesSound];
    SCStreamConfiguration *configuration = self.configuration;
    configuration.capturesAudio = screenAudio;
    if (screenAudio) {
        configuration.sampleRate = 48000;
        configuration.channelCount = 2;
        configuration.excludesCurrentProcessAudio = YES;
    }
    SCContentFilter *filter = rdx_display_filter(display, _preparedContent);
    /* The application's windows alone, with its menus, sheets and popups, and nothing of other applications. */
    if (_appOwner)
        filter = [[SCContentFilter alloc] initWithDisplay:display includingApplications:@[_appOwner]
            exceptingWindows:@[]];
    self.stream = [[SCStream alloc] initWithFilter:filter configuration:configuration delegate:self];
    NSError *outputError = nil;
    if (![self.stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:self.outputQueue error:&outputError]) {
        [self end:RDX_DESKTOP_FAILED];
        return;
    }
    self.screenRegistered = YES;
    if (screenAudio) {
        if (![self.stream addStreamOutput:self type:SCStreamOutputTypeAudio
            sampleHandlerQueue:self.audioOutputQueue error:&outputError]) {
            [self end:RDX_DESKTOP_FAILED];
            return;
        }
        self.audioRegistered = YES;
    }
    [self setPhase:RDX_DESKTOP_STARTING];
    atomic_store(&self->_acceptFrames, true);
#if !RDX_RELEASE_HOST
    if (_tap) rdx_audio_tap_hand_on(_tap);
#endif
    [self.stream startCaptureWithCompletionHandler:^(NSError *startError) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (startError) {
                if (self.state.phase == RDX_DESKTOP_STARTING) {
                    rdx_desktop_capture_state state = self.state;
                    state.outcome = RDX_DESKTOP_FAILED;
                    self.state = state;
                }
                atomic_store(&self->_acceptFrames, false);
                [self markAppEnded:RDX_DESKTOP_APP_CAPTURE_FAILED];
                [self setPhase:RDX_DESKTOP_STOPPING];
                [self armCleanupDeadline];
                [self removeOutputAndDrain];
            } else if (self.state.phase == RDX_DESKTOP_AWAITING_START) {
                [self stopStream];
            } else {
                self->_hasRun = YES;
                [self setPhase:RDX_DESKTOP_RUNNING];
                if (self->_appBundle) [self appWindowRuns];
                [self applyConfiguration];
            }
        });
    }];
}
- (BOOL)consumeAudio:(CMSampleBufferRef)sample clock:(CMClockRef)clock {
    CMItemCount frameCount = CMSampleBufferGetNumSamples(sample);
    if (frameCount == 0) return YES;
    if (frameCount < 0 || frameCount > 4800) return NO;
    CMFormatDescriptionRef description = CMSampleBufferGetFormatDescription(sample);
    if (!description || CMFormatDescriptionGetMediaType(description) != kCMMediaType_Audio) return NO;
    const AudioStreamBasicDescription *format = CMAudioFormatDescriptionGetStreamBasicDescription(description);
    BOOL floating, planar;
    if (!rdx_audio_format(format, &floating, &planar)) return NO;
    CMBlockBufferRef data = CMSampleBufferGetDataBuffer(sample);
    size_t pcmBytes = (size_t)frameCount * (floating ? sizeof(float) : sizeof(int16_t)) * 2;
    if (!data || CMBlockBufferGetDataLength(data) < pcmBytes ||
        CMBlockBufferGetDataLength(data) > 4800 * 2 * sizeof(float) + 32) return NO;
    CMTime time = CMSampleBufferGetPresentationTimeStamp(sample);
    if (!CMTIME_IS_NUMERIC(time) || time.epoch != 0 || time.timescale <= 0) return NO;
    CMClockRef hostClock = CMClockGetHostTimeClock();
    if (!clock || !hostClock) return NO;
    time = CMSyncConvertTime(time, clock, hostClock);
    if (!CMTIME_IS_NUMERIC(time) || time.epoch != 0 || time.timescale <= 0) return NO;
    CMTime micros = CMTimeConvertScale(time, 1000000, kCMTimeRoundingMethod_RoundTowardZero);
    if (!CMTIME_IS_NUMERIC(micros) || micros.value <= 0) return NO;

    union {
        AudioBufferList list;
        uint8_t bytes[offsetof(AudioBufferList, mBuffers) + 2 * sizeof(AudioBuffer)];
    } storage = {0};
    CMBlockBufferRef retained = NULL;
    size_t needed = 0;
    OSStatus result = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sample, &needed,
        &storage.list, sizeof(storage), kCFAllocatorDefault, kCFAllocatorDefault,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &retained);
    BOOL valid = result == noErr && retained && needed <= sizeof(storage) &&
        storage.list.mNumberBuffers == (planar ? 2u : 1u);
    for (uint32_t i = 0; valid && i < storage.list.mNumberBuffers; i++) {
        AudioBuffer buffer = storage.list.mBuffers[i];
        valid = buffer.mNumberChannels == (planar ? 1u : 2u) && buffer.mData &&
            buffer.mDataByteSize >= (size_t)frameCount * format->mBytesPerFrame;
    }
    if (valid && CMTIME_IS_NUMERIC(_audioExpectedTime)) {
        CMTime gap = CMTimeConvertScale(CMTimeSubtract(time, _audioExpectedTime),
            1000000, kCMTimeRoundingMethod_RoundTowardZero);
        if (!CMTIME_IS_NUMERIC(gap)) valid = NO;
        else if (gap.value < -1 || gap.value > 1) _audioFrames = 0;
    }
    for (size_t frame = 0; valid && frame < (size_t)frameCount && atomic_load(&_acceptFrames); frame++) {
        if (_audioFrames == 0) _audioBlockTime = CMTimeAdd(time, CMTimeMake((int64_t)frame, 48000));
        for (size_t channel = 0; channel < 2; channel++) {
            if (!rdx_audio_sample(&storage.list, floating, planar, frame, channel,
                &_audioSamples[_audioFrames * 2 + channel])) {
                valid = NO;
                break;
            }
        }
        if (!valid) break;
        if (++_audioFrames == 480) {
            CMTime timestamp = CMTimeConvertScale(_audioBlockTime, 1000000,
                kCMTimeRoundingMethod_RoundTowardZero);
            if (!CMTIME_IS_NUMERIC(timestamp) || timestamp.value <= _lastAudioTimestamp) {
                valid = NO;
                break;
            }
            _lastAudioTimestamp = timestamp.value;
            if (atomic_load(&_acceptFrames))
                self.audioCallback(self.context, _audioSamples, 960, timestamp.value);
            _audioFrames = 0;
        }
    }
    if (valid) {
        _audioExpectedTime = CMTimeAdd(time, CMTimeMake(frameCount, 48000));
    } else {
        _audioFrames = 0;
        _audioExpectedTime = kCMTimeInvalid;
    }
    if (retained) CFRelease(retained);
    return valid;
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (!atomic_load(&_acceptFrames) || !CMSampleBufferIsValid(sample) ||
            !CMSampleBufferDataIsReady(sample)) return;
        if (type == SCStreamOutputTypeAudio) {
            if (self.audioCallback && ![self consumeAudio:sample clock:stream.synchronizationClock]) {
                /* Drop single ScreenCaptureKit audio glitches (route switch, format blip, backward
                   clock, NaN) and restart block accumulation instead of tearing down video+audio. */
                _audioFrames = 0;
                _audioExpectedTime = kCMTimeInvalid;
                if (++_audioRefusedCount == 1)
                    os_log(rdx_capture_log(), "audio_capture sck_refused");
            }
            return;
        }
        if (type != SCStreamOutputTypeScreen) return;
        int64_t arrived_us = rdx_desktop_host_time_us();
        NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        NSNumber *status = attachments.firstObject[SCStreamFrameInfoStatus];
        if (![status isKindOfClass:NSNumber.class] || status.integerValue != SCFrameStatusComplete) return;
        CVPixelBufferRef pixels = CMSampleBufferGetImageBuffer(sample);
        BOOL nv12 = self.pixelCallback != NULL &&
            atomic_load_explicit(&_expectedPixelFormat, memory_order_acquire) == RDX_DESKTOP_PIXELS_NV12;
        if (!pixels || !(nv12 ? rdx_capture_is_nv12(pixels) : rdx_capture_is_bgra(pixels))) return;
        size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
        if (!width || !height || width > self.config.max_width || height > self.config.max_height) return;
        /* Bytes only for BGRA, which the frame callback reads; 420v goes to the pixel callback as a buffer. */
        size_t stride = nv12 ? 0 : CVPixelBufferGetBytesPerRow(pixels);
        if (!nv12 && (width > SIZE_MAX / 4 || stride < width * 4 || stride > SIZE_MAX / height)) return;
        size_t length = stride * height;
        if (!nv12 && CVPixelBufferGetDataSize(pixels) < length) return;
        CMTime time = CMSampleBufferGetPresentationTimeStamp(sample);
        if (!CMTIME_IS_NUMERIC(time) || time.epoch != 0 || time.timescale <= 0) return;
        CMTime micros = CMTimeConvertScale(time, 1000000, kCMTimeRoundingMethod_RoundTowardZero);
        if (!CMTIME_IS_NUMERIC(micros) || micros.value <= 0 || micros.value <= _lastTimestamp) return;
        uint32_t owed = 0;
        if (![self repointPasses:attachments.firstObject
                presented:rdx_host_time_us_of(time, stream.synchronizationClock) owed:&owed]) return;
        if (self.pixelCallback) {
            if (nv12) [self tagNv12:pixels];
            if ([self deliverPixels:pixels time:time micros:micros.value length:length stride:stride
                    clock:stream.synchronizationClock arrived:arrived_us copies:!nv12])
                [self repointDelivered:owed];
            return;
        }
        if (CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return;
        const uint8_t *bytes = CVPixelBufferGetBaseAddress(pixels);
        if (bytes && atomic_load(&_acceptFrames)) {
            if (_lastTimestamp == 0) dispatch_async(dispatch_get_main_queue(), ^{ [self cancelFirstDeadline]; });
            _lastTimestamp = micros.value;
            self.frameCallback(self.context, bytes, length, width, height, stride, micros.value);
            [self repointDelivered:owed];
            [self recordDelivery:arrived_us presented:rdx_host_time_us_of(time, stream.synchronizationClock)];
        }
        CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);
    }
}
/* ScreenCaptureKit was asked for sRGB through the BT.709 matrix, and the tags say so: VideoToolbox colour-matches a
   420v buffer whose tags differ from the encoder's (BT.709 transfer moved mid-grey by 10 code values, a BT.601 matrix
   the primaries by up to 31), while matching tags pass it through. The first sample's own tags are logged once, as
   ScreenCaptureKit gave them. */
- (void)tagNv12:(CVPixelBufferRef)pixels {
    if (!_nv12TagsLogged) {
        _nv12TagsLogged = YES;
        id matrix = (__bridge_transfer id)CVBufferCopyAttachment(pixels, kCVImageBufferYCbCrMatrixKey, NULL);
        id primaries = (__bridge_transfer id)CVBufferCopyAttachment(pixels, kCVImageBufferColorPrimariesKey, NULL);
        id transfer = (__bridge_transfer id)CVBufferCopyAttachment(pixels, kCVImageBufferTransferFunctionKey, NULL);
        os_log(rdx_capture_log(), "capture_nv12 matrix=%{public}@ primaries=%{public}@ transfer=%{public}@", matrix,
            primaries, transfer);
    }
    CVBufferSetAttachment(pixels, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_sRGB,
        kCVAttachmentMode_ShouldPropagate);
}
/* A sample with a pixel callback: the callback sees every sample and decides whether the frame callback runs, which
   it never does for a sample that does not `copies` (420v); the sample counts for the first-frame deadline, the
   monotonic check and the delivery age either way. Returns whether the pixel callback saw it. */
- (BOOL)deliverPixels:(CVPixelBufferRef)pixels time:(CMTime)time micros:(int64_t)micros length:(size_t)length
    stride:(size_t)stride clock:(CMClockRef)clock arrived:(int64_t)arrived_us copies:(BOOL)copies {
    if (!atomic_load(&_acceptFrames)) return NO;
    if (_lastTimestamp == 0) dispatch_async(dispatch_get_main_queue(), ^{ [self cancelFirstDeadline]; });
    _lastTimestamp = micros;
    int64_t presented_us = rdx_host_time_us_of(time, clock);
    BOOL frame = self.pixelCallback(self.pixelContext, pixels, presented_us > 0 ? presented_us : micros) != 0 &&
        copies;
    if (frame && CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) == kCVReturnSuccess) {
        const uint8_t *bytes = CVPixelBufferGetBaseAddress(pixels);
        if (bytes && atomic_load(&_acceptFrames))
            self.frameCallback(self.context, bytes, length, CVPixelBufferGetWidth(pixels),
                CVPixelBufferGetHeight(pixels), stride, micros);
        CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);
    }
    [self recordDelivery:arrived_us presented:presented_us];
    return YES;
}
#if RDX_DESKTOP_CAPTURE_TESTING
/* Tests only: a complete screen sample through the stream output handler, as if the stream were running. */
- (uint32_t)testDeliver:(CVPixelBufferRef)pixels presentation:(int64_t)presentation_us {
    CMVideoFormatDescriptionRef format = NULL;
    if (CMVideoFormatDescriptionCreateForImageBuffer(kCFAllocatorDefault, pixels, &format) != noErr)
        return RDX_DESKTOP_INVALID;
    CMSampleTimingInfo timing = {kCMTimeInvalid, CMTimeMake(presentation_us, 1000000), kCMTimeInvalid};
    CMSampleBufferRef sample = NULL;
    OSStatus status = CMSampleBufferCreateReadyWithImageBuffer(kCFAllocatorDefault, pixels, format, &timing,
        &sample);
    CFRelease(format);
    if (status != noErr) return RDX_DESKTOP_INVALID;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, true);
    CFMutableDictionaryRef first = (CFMutableDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
    CFDictionarySetValue(first, (__bridge CFStringRef)SCStreamFrameInfoStatus,
        (__bridge CFNumberRef)@(SCFrameStatusComplete));
    atomic_store(&_acceptFrames, true);
    /* No stream: its synchronization clock reads as the host clock. */
    SCStream *_Nullable noStream = nil;
    [self stream:noStream didOutputSampleBuffer:sample ofType:SCStreamOutputTypeScreen];
    CFRelease(sample);
    return RDX_DESKTOP_OK;
}
#endif
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    rdx_stop_domain domain = rdx_stop_domain_of(error);
    long code = error ? (long)error.code : 0;
    dispatch_async(dispatch_get_main_queue(), ^{
        /* A stream a re-point replaced is gone already. */
        if (stream != self.stream) return;
#if !RDX_RELEASE_HOST
        if (self.state.phase == RDX_DESKTOP_STOPPING && [self stopFaultDiscards:0]) return;
#endif
        os_log(rdx_capture_log(), "capture_delegate_stopped domain=%{public}s code=%ld phase=%u",
            rdx_stop_domain_name(domain), code, self.state.phase);
        if (self.state.phase == RDX_DESKTOP_FINISHED) return;
        /* While stopping, the stream is gone: the same as a stop that ended. */
        uint32_t actions = rdx_capture_stop_delegate_stopped(&self->_stop);
        if (actions) [self perform:actions];
        else if (![self streamLostWith:domain code:code]) [self end:RDX_DESKTOP_FAILED];
    });
}
@end

static RDXDesktopCapture *owner(rdx_desktop_capture *capture) { return (__bridge RDXDesktopCapture *)(void *)capture; }
uint32_t rdx_desktop_capture_create(const rdx_desktop_capture_config *config,
    rdx_desktop_frame_callback frame_callback, rdx_desktop_audio_callback audio_callback,
    rdx_desktop_state_callback state_callback,
    void *context, rdx_desktop_capture **capture) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || *capture) return RDX_DESKTOP_INVALID;
    if (!config || !frame_callback || !state_callback || !config->max_width || config->max_width > 8192 ||
        !config->max_height || config->max_height > 8192 ||
        (uint64_t)config->max_width * config->max_height > 16 * 1024 * 1024 ||
        !config->fps || config->fps > 60) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = [[RDXDesktopCapture alloc] init];
    object.config = *config;
    object.frameCallback = frame_callback;
    object.audioCallback = audio_callback;
    object.stateCallback = state_callback;
    object.context = context;
    *capture = (rdx_desktop_capture *)(__bridge_retained void *)object;
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_begin(rdx_desktop_capture *capture) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture) return RDX_DESKTOP_INVALID;
    if (owner(capture).state.phase != RDX_DESKTOP_IDLE) return RDX_DESKTOP_BUSY;
    [owner(capture) begin];
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_stop(rdx_desktop_capture *capture) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture) return RDX_DESKTOP_INVALID;
    [owner(capture) end:RDX_DESKTOP_STOPPED];
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_snapshot(rdx_desktop_capture *capture, rdx_desktop_capture_state *state) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || !state) return RDX_DESKTOP_INVALID;
    *state = owner(capture).state;
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_set_audio_source(rdx_desktop_capture *capture, uint32_t source) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || (source != RDX_DESKTOP_AUDIO_SCREEN_CAPTURE && source != RDX_DESKTOP_AUDIO_TAP))
        return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.state.phase != RDX_DESKTOP_IDLE) return RDX_DESKTOP_BUSY;
    object->_audioRequest = source;
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_audio_source(rdx_desktop_capture *capture) {
    if (!NSThread.isMainThread || !capture) return RDX_DESKTOP_AUDIO_NONE;
    return owner(capture)->_audioSource;
}
int32_t rdx_desktop_audio_tap_preference(void) {
#if RDX_RELEASE_HOST
    return 0;
#else
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXDirectAudioTap"];
    if (!value) return -1;
    /* Exactly the string "1" is on. "0" and every other value, of any type, are off. */
    return [value isKindOfClass:NSString.class] && [value isEqualToString:@"1"] ? 1 : 0;
#endif
}
uint32_t rdx_desktop_capture_set_frame_rate(rdx_desktop_capture *capture, uint32_t fps) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || fps < 1 || fps > RDX_CAPTURE_MAX_FPS) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.state.phase != RDX_DESKTOP_IDLE) return RDX_DESKTOP_BUSY;
    object.captureRate = fps;
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_set_pixel_callback(rdx_desktop_capture *capture, rdx_desktop_pixel_callback callback,
    void *context) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.state.phase != RDX_DESKTOP_IDLE) return RDX_DESKTOP_BUSY;
    object.pixelCallback = callback;
    object.pixelContext = callback ? context : NULL;
    return RDX_DESKTOP_OK;
}
int32_t rdx_desktop_capture_nv12_preference(void) {
#if RDX_RELEASE_HOST
    return -1;
#else
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXDirectCaptureNV12"];
    /* The string "1" is on and "0" is off. Every other value, of any type, is the default. */
    if (![value isKindOfClass:NSString.class]) return -1;
    if ([value isEqualToString:@"1"]) return 1;
    return [value isEqualToString:@"0"] ? 0 : -1;
#endif
}
uint32_t rdx_desktop_capture_set_pixel_format(rdx_desktop_capture *capture, uint32_t format) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || (format != RDX_DESKTOP_PIXELS_BGRA && format != RDX_DESKTOP_PIXELS_NV12))
        return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.state.phase != RDX_DESKTOP_IDLE) return RDX_DESKTOP_BUSY;
    object.pixelFormat = format;
    atomic_store_explicit(&object->_expectedPixelFormat, format, memory_order_release);
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_update_pixel_format(rdx_desktop_capture *capture, uint32_t format) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || (format != RDX_DESKTOP_PIXELS_BGRA && format != RDX_DESKTOP_PIXELS_NV12))
        return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.pixelFormat != format) object.refusedNv12 = -1;
    object.pixelFormat = format;
    atomic_store_explicit(&object->_expectedPixelFormat, format, memory_order_release);
    if (object.state.phase == RDX_DESKTOP_RUNNING) [object applyConfiguration];
    return RDX_DESKTOP_OK;
}
#if RDX_DESKTOP_CAPTURE_TESTING
uint32_t rdx_desktop_capture_test_deliver(rdx_desktop_capture *capture, CVPixelBufferRef pixels,
    int64_t presentation_us);
int32_t rdx_desktop_capture_test_queue_depth(rdx_desktop_capture *capture);
uint32_t rdx_desktop_capture_test_deliver(rdx_desktop_capture *capture, CVPixelBufferRef pixels,
    int64_t presentation_us) {
    if (!capture || !pixels) return RDX_DESKTOP_INVALID;
    return [owner(capture) testDeliver:pixels presentation:presentation_us];
}
int32_t rdx_desktop_capture_test_queue_depth(rdx_desktop_capture *capture) {
    return capture ? (int32_t)[owner(capture) queueDepth] : 0;
}
#endif
uint32_t rdx_desktop_capture_get_geometry(rdx_desktop_capture *capture, rdx_desktop_geometry *geometry) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || !geometry) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.state.phase != RDX_DESKTOP_RUNNING) return RDX_DESKTOP_BUSY;
    rdx_desktop_geometry selected = object.geometry;
    if (!rdx_display_geometry_matches_display(&selected)) return RDX_DESKTOP_BUSY;
    *geometry = selected;
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_set_cursor_visible(rdx_desktop_capture *capture, int32_t visible) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || (visible != 0 && visible != 1)) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.showsCursor != (BOOL)visible) object.refusedShowsCursor = -1;
    object.showsCursor = (BOOL)visible;
    [object applyConfiguration];
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_delivery_latency(rdx_desktop_capture *capture,
    rdx_latency_summary *summary, rdx_latency_summary *early) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || !summary || !early) return RDX_DESKTOP_INVALID;
    *summary = [owner(capture) deliveryAge];
    *early = [owner(capture) deliveryEarly];
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_set_max_size(rdx_desktop_capture *capture, uint32_t max_width,
    uint32_t max_height) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || (max_width == 0) != (max_height == 0)) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    uint32_t previousWidth = object.viewportWidth, previousHeight = object.viewportHeight;
    object.viewportWidth = max_width;
    object.viewportHeight = max_height;
    /* Before the display is known, the stream is created at this box's size. */
    if (object.geometry.pixel_width == 0) return RDX_DESKTOP_OK;
    rdx_capture_size size;
    if (![object fitViewport:&size]) {
        object.viewportWidth = previousWidth;
        object.viewportHeight = previousHeight;
        return RDX_DESKTOP_INVALID;
    }
    if (rdx_same_size(size, object.requestedSize)) return RDX_DESKTOP_OK;
    object.requestedSize = size;
    object.refusedSize = (rdx_capture_size){0, 0};
    [object applyConfiguration];
    return RDX_DESKTOP_OK;
}
int32_t rdx_desktop_capture_updating(rdx_desktop_capture *capture) {
    if (!NSThread.isMainThread || !capture) return -1;
    return owner(capture).configurationUpdating ? 1 : 0;
}
uint32_t rdx_desktop_capture_display(rdx_desktop_capture *capture) {
    if (!NSThread.isMainThread || !capture) return 0;
    return [owner(capture) displayShown];
}
uint32_t rdx_desktop_capture_follow_displays(rdx_desktop_capture *capture) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture) return RDX_DESKTOP_INVALID;
    [owner(capture) followDisplays];
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_repoint(rdx_desktop_capture *capture, uint32_t display_id, uint32_t fps) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || !display_id || fps < 1 || fps > RDX_CAPTURE_MAX_FPS) return RDX_DESKTOP_INVALID;
    return [owner(capture) repointTo:display_id fps:fps];
}
uint32_t rdx_desktop_capture_repoint_state(rdx_desktop_capture *capture, rdx_desktop_geometry *geometry) {
    if (!NSThread.isMainThread || !capture || !geometry) return RDX_DESKTOP_REPOINT_FAILED;
    return [owner(capture) repointState:geometry];
}
uint32_t rdx_desktop_capture_set_app(rdx_desktop_capture *capture, const char *bundle) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || !bundle || strnlen(bundle, 256) == 0 || strnlen(bundle, 256) > 255) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (object.state.phase != RDX_DESKTOP_IDLE) return RDX_DESKTOP_BUSY;
    NSString *app = [NSString stringWithUTF8String:bundle];
    if (!app) return RDX_DESKTOP_INVALID;
    object->_appBundle = app;
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_set_app_size(rdx_desktop_capture *capture, uint32_t width_pt, uint32_t height_pt) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || width_pt == 0 || height_pt == 0 || width_pt > 16384 || height_pt > 16384)
        return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    if (!object->_appBundle) return RDX_DESKTOP_INVALID;
    [object askAppSize:width_pt height:height_pt];
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_app_state(rdx_desktop_capture *capture, rdx_desktop_app_state *state) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || !state || !owner(capture)->_appBundle) return RDX_DESKTOP_INVALID;
    *state = owner(capture)->_appState;
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_still_window(rdx_desktop_capture *capture, rdx_still_window *window) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture || !window || !owner(capture)->_appBundle) return RDX_DESKTOP_INVALID;
    RDXDesktopCapture *object = owner(capture);
    /* The part the stream runs with, which the viewer sees, not one asked for and not yet applied. */
    rdx_app_rect applied = object->_appApplied;
    double scale = [object displayScale];
    BOOL isShown = object->_appState.phase == RDX_DESKTOP_APP_SHOWN && object.state.phase == RDX_DESKTOP_RUNNING &&
        object->_appPid > 0 && applied.width > 0 && applied.height > 0 && scale > 0;
    if (!isShown) return RDX_DESKTOP_BUSY;
    CGRect local = [object appLocalRect:applied];
    *window = (rdx_still_window){
        .process_id = object->_appPid,
        .display_id = object.geometry.display_id,
        .x = local.origin.x,
        .y = local.origin.y,
        .width = local.size.width,
        .height = local.size.height,
        .scale = scale,
    };
    return RDX_DESKTOP_OK;
}
uint32_t rdx_desktop_capture_release(rdx_desktop_capture *capture) {
    if (!NSThread.isMainThread) return RDX_DESKTOP_WRONG_THREAD;
    if (!capture) return RDX_DESKTOP_INVALID;
    uint32_t phase = owner(capture).state.phase;
    if (phase != RDX_DESKTOP_IDLE && phase != RDX_DESKTOP_FINISHED) return RDX_DESKTOP_BUSY;
    (void)CFBridgingRelease((void *)capture);
    return RDX_DESKTOP_OK;
}
