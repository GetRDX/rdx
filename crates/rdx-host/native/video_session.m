#import <AppKit/AppKit.h>
#import "video_session.h"
#import "input_wake.h"
#import "capture_rate.h"
#import "desktop_capture_size.h"
#import "app_window.h"
#import "viewing_notice.h"
#import <os/log.h>
#include <math.h>
#include <stdatomic.h>
#include <string.h>

static const uint32_t RDX_VIDEO_POLL_AUTHENTICATED = 1 << 0;
static const uint32_t RDX_VIDEO_POLL_STOP_REQUESTED = 1 << 1;
static const uint32_t RDX_VIDEO_POLL_WORKER_FINISHED = 1 << 2;
static const uint32_t RDX_VIDEO_POLL_HEVC_444 = 1 << 3;
static const uint32_t RDX_HOST_TICK_SHUTDOWN = 1 << 0;
static const uint32_t RDX_HOST_TICK_CONNECTED = 1 << 2;
static const uint32_t RDX_HOST_TICK_LAN_PEER = 1 << 3;
/* Capture alone did not stop cleanly: stopping the host ends it, and with the second bit
   the host restarts itself to end it. */
static const uint32_t RDX_HOST_TICK_CAPTURE_STUCK = 1 << 4;
static const uint32_t RDX_HOST_TICK_CAPTURE_RECOVERING = 1 << 5;
/* The host is stopping or restarting (HOST_STOPPING in public_host.rs). */
static const uint32_t RDX_HOST_TICK_STOPPING = 1 << 6;
/* A guest is in through a guest link, its link allows input, and the host offered it this
   Mac's sound (HOST_GUEST, HOST_GUEST_INPUT and HOST_GUEST_SOUND in public_host.rs). Only a
   host built with guest links sets them. */
static const uint32_t RDX_HOST_TICK_GUEST = 1 << 7;
static const uint32_t RDX_HOST_TICK_GUEST_INPUT = 1 << 8;
static const uint32_t RDX_HOST_TICK_GUEST_SOUND = 1 << 9;
/* A browser's Web Connect session is open (HOST_WEB in public_host.rs). */
static const uint32_t RDX_HOST_TICK_WEB = 1 << 10;
/* A connected viewer's microphone is actively forwarding audio (HOST_MIC_LIVE in public_host.rs). */
static const uint32_t RDX_HOST_TICK_MIC_LIVE = 1 << 11;
/* The menu's words for a guest, from rdx-words (rdx_host_app_set_guest_words): the title, and
   the line for what the guest may do, at index 1 for input and 2 for sound. Without them the
   menu says nothing of a guest. */
static NSString *rdxGuestTitle;
static NSString *rdxGuestLines[4];
/* Menu line shown while a remote microphone is live (rdx_words::mic::HOST_MENU_MIC_LIVE). */
static NSString *rdxMicLiveLine;
/* Capture is sized for this rate within the H.264 level limits. ScreenCaptureKit samples
   at up to rdx_capture_frame_rate and delivers only when the screen changes. */
static const uint32_t RDX_CAPTURE_FRAME_RATE = RDX_CAPTURE_STANDARD_FPS;
static const uint32_t RDX_CAPTURE_MAX_EDGE = RDX_CAPTURE_SESSION_MAX_EDGE;

@interface RDXVideoDelegate : NSObject
@property(nonatomic) void *context;
/* What capture's pixel callback is handed: the session's shared state. */
@property(nonatomic) void *frameContext;
@property(nonatomic) rdx_video_input_tick inputTick;
@property(nonatomic) rdx_video_input_drain inputDrain;
@property(nonatomic) rdx_video_input_wake_attach attachInputWake;
@property(nonatomic) rdx_video_viewport viewport;
@property(nonatomic) rdx_video_latency_report latencyReport;
@property(nonatomic) rdx_video_capture_rate captureRate;
@property(nonatomic) rdx_video_display_turn displayTurn;
/* The display shown, 0 for none, and how many there are, 0 without following displays. */
@property(nonatomic) uint32_t displayPosition;
@property(nonatomic) uint32_t displayCount;
@property(nonatomic) BOOL reportedLatency;
@property(nonatomic) uint32_t libraryMaxFps;
@property(nonatomic) uint32_t captureFps;
@property(nonatomic) CFRunLoopSourceRef inputWake;
@property(nonatomic) rdx_video_poll poll;
@property(nonatomic) rdx_video_stop stop;
@property(nonatomic) rdx_desktop_pixel_callback pixel;
@property(nonatomic) rdx_desktop_audio_callback audio;
/* The sound source a session asks capture for (rdx_desktop_capture_set_audio_source). */
@property(nonatomic) uint32_t audioSource;
/* What the stream delivers (rdx_desktop_capture_set_pixel_format). */
@property(nonatomic) uint32_t pixelFormat;
/* Direct sessions with HEVC 4:4:4 negotiated stay on 420v NV12 and switch to BGRA only while
   HEVC 4:4:4 is the active codec. */
@property(nonatomic) BOOL dynamicPixelFormat;
@property(nonatomic) uint32_t appliedPixelFormat;
@property(nonatomic) int32_t appliedCursorVisible;
@property(nonatomic) rdx_desktop_capture *capture;
/* The application whose window alone the capture shows (rdx_video_session_open_app), and the size in points the
   viewer asks for it, 0 x 0 until asked. */
@property(nonatomic, copy) NSString *appBundle;
@property(nonatomic) uint32_t appWidth;
@property(nonatomic) uint32_t appHeight;
@property(nonatomic) BOOL attemptedCapture;
@property(nonatomic) BOOL stopping;
@property(nonatomic) BOOL finished;
@property(nonatomic) BOOL cleanupUncertain;
@property(nonatomic) int32_t result;
@end

static __weak RDXVideoDelegate *rdxActiveSession;

/* Held while a remote viewer watches: keeps the display awake and asks the system not to
   coalesce or defer this process's timers and callbacks. */
static id<NSObject> rdx_begin_session_activity(NSString *reason) {
    return [NSProcessInfo.processInfo beginActivityWithOptions:NSActivityUserInitiated |
        NSActivityIdleDisplaySleepDisabled | NSActivityLatencyCritical reason:reason];
}

/* The refresh ceiling of the display, or 0 when no screen matches it. */
static uint32_t rdx_display_max_fps(CGDirectDisplayID display) {
    for (NSScreen *screen in NSScreen.screens) {
        NSNumber *number = screen.deviceDescription[@"NSScreenNumber"];
        if ([number isKindOfClass:NSNumber.class] && number.unsignedIntValue == display)
            return screen.maximumFramesPerSecond > 0 ? (uint32_t)screen.maximumFramesPerSecond : 0;
    }
    return 0;
}

/* Development hosts read the RDXCaptureHighRate user default (on unless set to NO) for
   each session, to compare 60 fps sampling with the display's refresh; release hosts always
   sample fast. */
static bool rdx_capture_high_rate_enabled(void) {
#if RDX_RELEASE_HOST
    return true;
#else
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXCaptureHighRate"];
    return value == nil || [NSUserDefaults.standardUserDefaults boolForKey:@"RDXCaptureHighRate"];
#endif
}

int32_t rdx_video_direct_media_allowed(void) {
#if RDX_RELEASE_HOST
    return 0;
#else
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXDirectMedia"];
    return value == nil || [NSUserDefaults.standardUserDefaults boolForKey:@"RDXDirectMedia"];
#endif
}

size_t rdx_video_direct_media_fault(char *out, size_t capacity) {
    if (!out || capacity == 0) return 0;
    out[0] = 0;
#if RDX_RELEASE_HOST
    return 0;
#else
    id value = [NSUserDefaults.standardUserDefaults objectForKey:@"RDXDirectMediaFault"];
    if (![value isKindOfClass:NSString.class]) return 0;
    const char *text = [(NSString *)value UTF8String];
    size_t length = text ? strlen(text) : 0;
    if (length == 0 || length >= capacity) return 0;
    memcpy(out, text, length + 1);
    return length;
#endif
}

static void captureState(void *context, rdx_desktop_capture_state state) {
    (void)context;
    (void)state;
}

/* Capture copies a sample's bytes only when the pixel callback asks for them, which the
   session's never does (issue 402 removed the WebRTC video that read them). */
static void ignoreFrame(void *context, const uint8_t *bytes, size_t length, size_t width,
    size_t height, size_t stride, int64_t timestamp_us) {
    (void)context;
    (void)bytes;
    (void)length;
    (void)width;
    (void)height;
    (void)stride;
    (void)timestamp_us;
}

static void drainInput(void *info);

@implementation RDXVideoDelegate
/* Returns NO when the session failed. */
- (BOOL)turnDisplays {
    uint32_t position = 0, count = 0;
    if (self.displayTurn(self.context, self.capture, &position, &count) != 0) {
        [self failAndDisconnect];
        return NO;
    }
    self.displayPosition = position;
    self.displayCount = count;
    return YES;
}
/* Created before input can arrive; Rust receives its own retained handle for signalling. */
- (void)startInputWake {
    self.inputWake = rdx_input_wake_create((__bridge void *)self, drainInput);
    if (self.inputWake) self.attachInputWake(self.context, (void *)CFRetain(self.inputWake));
}
/* Must run on the main thread before the Rust context or this delegate is freed. */
- (void)stopInputWake {
    if (!self.inputWake) return;
    rdx_input_wake_invalidate(self.inputWake);
    CFRelease(self.inputWake);
    self.inputWake = NULL;
}
- (void)syncCaptureControls:(uint32_t)flags {
    if (!self.capture || self.stopping || self.finished) return;
    uint32_t viewportWidth = 0, viewportHeight = 0;
    if (self.viewport(self.context, &viewportWidth, &viewportHeight))
        (void)rdx_desktop_capture_set_max_size(self.capture, viewportWidth, viewportHeight);
    if (self.dynamicPixelFormat) {
        uint32_t desired = (flags & RDX_VIDEO_POLL_HEVC_444) != 0
            ? RDX_DESKTOP_PIXELS_BGRA : RDX_DESKTOP_PIXELS_NV12;
        if (desired != self.appliedPixelFormat) {
            self.appliedPixelFormat = desired;
            (void)rdx_desktop_capture_update_pixel_format(self.capture, desired);
        }
    }
}
- (void)drainInput {
    if (self.stopping || self.finished) return;
    if (![self turnDisplays]) return;
    rdx_desktop_geometry geometry = {0};
    const rdx_desktop_geometry *input_geometry = NULL;
    if (self.capture && rdx_desktop_capture_get_geometry(self.capture, &geometry) == RDX_DESKTOP_OK)
        input_geometry = &geometry;
    if (self.inputDrain(self.context, input_geometry) != 0) {
        [self failAndDisconnect];
        return;
    }
    [self syncCaptureControls:self.poll(self.context)];
}
- (void)failAndDisconnect {
    self.result = 1;
    [self disconnect:nil];
}

- (void)disconnect:(id)sender {
    (void)sender;
    self.stopping = YES;
    self.stop(self.context);
}
- (void)tick:(NSTimer *)timer {
    (void)timer;
    uint32_t flags = self.poll(self.context);
    if (flags & (RDX_VIDEO_POLL_STOP_REQUESTED | RDX_VIDEO_POLL_WORKER_FINISHED)) {
        [self disconnect:nil];
    }
    /* Stop before the input tick: stopping makes the cursor drawn again, and a
       configuration update issued in the same moment as the stop can crash replayd and lose
       the stop's completion. */
    if (self.stopping && self.capture) rdx_desktop_capture_stop(self.capture);
    if (!self.stopping) (void)[self turnDisplays];
    rdx_desktop_geometry geometry = {0};
    const rdx_desktop_geometry *input_geometry = NULL;
    if (!self.stopping && self.capture &&
        rdx_desktop_capture_get_geometry(self.capture, &geometry) == RDX_DESKTOP_OK)
        input_geometry = &geometry;
    int32_t drawCursor = 1;
    if (self.inputTick(self.context, input_geometry, &drawCursor) != 0) {
        [self failAndDisconnect];
    }
    if (self.capture && !self.stopping) {
        int32_t visible = drawCursor ? 1 : 0;
        if (visible != self.appliedCursorVisible) {
            self.appliedCursorVisible = visible;
            rdx_desktop_capture_set_cursor_visible(self.capture, visible);
        }
    }
    BOOL cleanupUncertain = NO;
    if ((flags & RDX_VIDEO_POLL_AUTHENTICATED) && !self.stopping && !self.attemptedCapture) {
        self.attemptedCapture = YES;
        rdx_desktop_capture_config config = {RDX_CAPTURE_MAX_EDGE, RDX_CAPTURE_MAX_EDGE,
            RDX_CAPTURE_FRAME_RATE};
        rdx_desktop_capture *capture = NULL;
        self.captureFps = rdx_capture_frame_rate(rdx_display_max_fps(CGMainDisplayID()),
            self.libraryMaxFps, rdx_capture_high_rate_enabled());
        if (rdx_desktop_capture_create(&config, ignoreFrame, self.audio, captureState, self.frameContext, &capture) != RDX_DESKTOP_OK) {
            [self failAndDisconnect];
        } else {
            BOOL configured = rdx_desktop_capture_set_frame_rate(capture, self.captureFps) == RDX_DESKTOP_OK;
            if (configured) self.captureRate(self.context, self.captureFps);
            /* Installed before begin: capture starts at authentication, before the first
               Direct attempt (docs/direct.md §8.2). */
            if (configured && self.pixel) {
                configured = rdx_desktop_capture_set_pixel_callback(capture, self.pixel, self.frameContext)
                    == RDX_DESKTOP_OK;
            }
            if (configured) {
                uint32_t startFormat = self.pixelFormat;
                if (self.pixel && self.pixelFormat == RDX_DESKTOP_PIXELS_BGRA &&
                    rdx_desktop_capture_nv12_preference() != 0) {
                    self.dynamicPixelFormat = YES;
                    startFormat = (flags & RDX_VIDEO_POLL_HEVC_444) != 0
                        ? RDX_DESKTOP_PIXELS_BGRA : RDX_DESKTOP_PIXELS_NV12;
                }
                self.appliedPixelFormat = startFormat;
                configured = rdx_desktop_capture_set_pixel_format(capture, startFormat) == RDX_DESKTOP_OK;
            }
            if (configured && self.audio && self.audioSource == RDX_DESKTOP_AUDIO_TAP) {
                configured = rdx_desktop_capture_set_audio_source(capture, RDX_DESKTOP_AUDIO_TAP)
                    == RDX_DESKTOP_OK;
            }
            if (configured && self.appBundle) {
                configured = rdx_desktop_capture_set_app(capture, self.appBundle.UTF8String) == RDX_DESKTOP_OK;
            }
            if (configured && self.appBundle && self.appWidth) {
                (void)rdx_desktop_capture_set_app_size(capture, self.appWidth, self.appHeight);
            }
            if (configured && rdx_desktop_capture_begin(capture) == RDX_DESKTOP_OK) {
                self.capture = capture;
                self.appliedCursorVisible = -1;
            } else {
                (void)rdx_desktop_capture_release(capture);
                [self failAndDisconnect];
            }
        }
    }
    BOOL captureFinished = self.capture == NULL;
    if (self.capture != NULL) {
        [self syncCaptureControls:flags];
        if (self.stopping) rdx_desktop_capture_stop(self.capture);
        rdx_desktop_capture_state state = {0};
        if (rdx_desktop_capture_snapshot(self.capture, &state) != RDX_DESKTOP_OK) {
            [self failAndDisconnect];
            return;
        }
        if (state.cleanup == RDX_DESKTOP_CLEANUP_UNCERTAIN) {
            cleanupUncertain = YES;
            [self disconnect:nil];
        }
        if (state.phase == RDX_DESKTOP_FINISHED) {
            if (state.outcome != RDX_DESKTOP_STOPPED || state.cleanup != RDX_DESKTOP_CLEANUP_CONFIRMED)
                self.result = 1;
            [self disconnect:nil];
            rdx_latency_summary delivery = {0}, early = {0};
            if (!self.reportedLatency &&
                rdx_desktop_capture_delivery_latency(self.capture, &delivery, &early) == RDX_DESKTOP_OK) {
                self.reportedLatency = YES;
                self.latencyReport(self.context, &delivery, &early, self.captureFps,
                    rdx_desktop_capture_audio_source(self.capture));
            }
            if (rdx_desktop_capture_release(self.capture) == RDX_DESKTOP_OK) {
                self.capture = NULL;
                self.appliedCursorVisible = -1;
                captureFinished = YES;
            }
        }
    }
    self.cleanupUncertain = cleanupUncertain;
    if ((flags & RDX_VIDEO_POLL_WORKER_FINISHED) && captureFinished) self.finished = YES;
}
@end

static void drainInput(void *info) {
    [(__bridge RDXVideoDelegate *)info drainInput];
}

void rdx_video_log_latency(const rdx_latency_summary *delivery, const rdx_latency_summary *input,
    uint64_t unmatched_inputs, const char *stages) {
    if (!delivery || !input) return;
    os_log_t log = os_log_create("dev.panicisreal.rdx.host", "latency");
    /* The stages are numbers and fixed names only, so they are logged as public. */
    os_log(log, "capture_delivery_us count=%llu p50=%lld p90=%lld max=%lld "
        "input_post_to_presentation_us count=%llu p50=%lld p90=%lld max=%lld unmatched=%llu"
        "%{public}s%{public}s",
        (unsigned long long)delivery->count, (long long)delivery->p50_us,
        (long long)delivery->p90_us, (long long)delivery->max_us,
        (unsigned long long)input->count, (long long)input->p50_us, (long long)input->p90_us,
        (long long)input->max_us, (unsigned long long)unmatched_inputs,
        stages && stages[0] ? " " : "", stages ? stages : "");
}

void rdx_video_log_latency_stages(const char *stages) {
    if (!stages || !stages[0]) return;
    os_log_t log = os_log_create("dev.panicisreal.rdx.host", "latency");
    /* Numbers and fixed names only, so they are logged as public. */
    os_log(log, "%{public}s", stages);
}

void rdx_video_log_direct_media(const char *note) {
    if (!note || !note[0]) return;
    os_log_t log = os_log_create("dev.panicisreal.rdx.host", "direct_media");
    /* Notes are fixed text and counts, never addresses (docs/direct.md §3.8). */
    os_log(log, "%{public}s", note);
}

void rdx_video_input_wake_signal(void *wake) {
    if (wake) rdx_input_wake_signal((CFRunLoopSourceRef)wake);
}

void rdx_video_input_wake_release(void *wake) {
    if (wake) CFRelease(wake);
}

void *rdx_video_session_create(void *context, void *frame_context,
    rdx_video_poll poll, rdx_video_stop stop,
    rdx_desktop_audio_callback audio, rdx_video_input_tick input_tick,
    rdx_video_input_drain input_drain, rdx_video_input_wake_attach attach_input_wake,
    rdx_video_viewport viewport, rdx_video_latency_report latency_report,
    rdx_video_capture_rate capture_rate, uint32_t library_max_fps,
    rdx_desktop_pixel_callback pixel, rdx_video_display_turn display_turn, uint32_t audio_source,
    uint32_t pixel_format) {
    if (![NSThread isMainThread] || !context || !frame_context || !poll || !stop ||
        !input_tick || !input_drain || !attach_input_wake || !viewport || !latency_report ||
        !capture_rate || !display_turn)
        return NULL;
    RDXVideoDelegate *session = [[RDXVideoDelegate alloc] init];
    session.context = context;
    session.frameContext = frame_context;
    session.poll = poll;
    session.stop = stop;
    session.pixel = pixel;
    session.audio = audio;
    session.audioSource = audio_source;
    session.pixelFormat = pixel_format;
    session.appliedCursorVisible = -1;
    session.inputTick = input_tick;
    session.inputDrain = input_drain;
    session.attachInputWake = attach_input_wake;
    session.viewport = viewport;
    session.latencyReport = latency_report;
    session.captureRate = capture_rate;
    session.displayTurn = display_turn;
    session.libraryMaxFps = library_max_fps;
    rdxActiveSession = session;
    [session startInputWake];
    return (__bridge_retained void *)session;
}

uint32_t rdx_video_session_tick(void *owner) {
    if (![NSThread isMainThread] || !owner) return 4;
    RDXVideoDelegate *session = (__bridge RDXVideoDelegate *)owner;
    if (!session.finished) [session tick:nil];
    return (session.finished ? 1 : 0) | (session.result ? 2 : 0) |
        (session.cleanupUncertain ? 4 : 0);
}

/* Not declared in video_session.h: only the installed host's Rust side calls these. */
uint32_t rdx_video_session_capture_status(void *owner, uint32_t *phase, uint32_t *cleanup,
    int32_t *updating);
void rdx_video_log_lifecycle(const char *line);
void rdx_video_notify_capture_controls(void);
uint32_t rdx_video_session_open_app(void *owner, const char *bundle);
uint32_t rdx_video_session_app_size(void *owner, uint32_t width_pt, uint32_t height_pt);
uint32_t rdx_video_session_app_state(void *owner, rdx_desktop_app_state *state);
uint32_t rdx_video_app_list(rdx_desktop_app *apps, uint32_t capacity);
uint32_t rdx_video_app_icon(const char *bundle, uint32_t edge, uint8_t *png, uint32_t capacity);

void rdx_video_notify_capture_controls(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        RDXVideoDelegate *session = rdxActiveSession;
        if (session && !session.stopping && !session.finished) {
            [session syncCaptureControls:session.poll(session.context)];
        }
    });
}

/* One application's window in place of the desktop (desktop_capture.h), for a session that settled `app-window`.
   Main thread. open_app, before the session's capture is made: 0, or 1 for no or a too long bundle identifier, 2 off the main thread or without a session, 3 once capture was made. app_size: 0 once kept for the
   capture, 1 for a zero edge or one above 16384 points, 2 off the main thread or without a session. app_state: 0
   with the capture's state, 1 while the session has no such capture, 2 off the main thread or without a session. */
uint32_t rdx_video_session_open_app(void *owner, const char *bundle) {
    if (![NSThread isMainThread] || !owner) return 2;
    if (!bundle || strnlen(bundle, 256) == 0 || strnlen(bundle, 256) > 255) return 1;
    RDXVideoDelegate *session = (__bridge RDXVideoDelegate *)owner;
    if (session.attemptedCapture) return 3;
    NSString *app = [NSString stringWithUTF8String:bundle];
    if (!app) return 1;
    session.appBundle = app;
    return 0;
}

uint32_t rdx_video_session_app_size(void *owner, uint32_t width_pt, uint32_t height_pt) {
    if (![NSThread isMainThread] || !owner) return 2;
    if (width_pt == 0 || height_pt == 0 || width_pt > 16384 || height_pt > 16384) return 1;
    RDXVideoDelegate *session = (__bridge RDXVideoDelegate *)owner;
    session.appWidth = width_pt;
    session.appHeight = height_pt;
    if (session.capture && session.appBundle)
        (void)rdx_desktop_capture_set_app_size(session.capture, width_pt, height_pt);
    return 0;
}

uint32_t rdx_video_session_app_state(void *owner, rdx_desktop_app_state *state) {
    if (![NSThread isMainThread] || !owner || !state) return 2;
    RDXVideoDelegate *session = (__bridge RDXVideoDelegate *)owner;
    if (!session.capture || !session.appBundle ||
        rdx_desktop_capture_app_state(session.capture, state) != RDX_DESKTOP_OK) return 1;
    return 0;
}

/* The applications this Mac can open for such a session (rdx_app_window_list). Any thread but the main one: it reads
   the disk. */
uint32_t rdx_video_app_list(rdx_desktop_app *apps, uint32_t capacity) {
    if ([NSThread isMainThread]) return 0;
    return rdx_app_window_list(apps, capacity);
}

/* The icon of the application such a session shows, as a PNG of edge x edge pixels (rdx_app_window_icon): its
   length, or 0 without one. Any thread but the main one: it reads the disk. */
uint32_t rdx_video_app_icon(const char *bundle, uint32_t edge, uint8_t *png, uint32_t capacity) {
    if (!bundle || strnlen(bundle, 256) == 0 || strnlen(bundle, 256) > 255) return 0;
    NSString *app = [NSString stringWithUTF8String:bundle];
    return app ? rdx_app_window_icon(app, edge, png, capacity) : 0;
}

/* The session's capture phase, cleanup and whether a configuration update is in flight,
   for diagnostics. Returns 1 and zeros when the session has no capture. */
uint32_t rdx_video_session_capture_status(void *owner, uint32_t *phase, uint32_t *cleanup,
    int32_t *updating) {
    if (![NSThread isMainThread] || !owner || !phase || !cleanup || !updating) return 2;
    RDXVideoDelegate *session = (__bridge RDXVideoDelegate *)owner;
    rdx_desktop_capture_state state = {0};
    if (!session.capture || rdx_desktop_capture_snapshot(session.capture, &state) != RDX_DESKTOP_OK) {
        *phase = 0;
        *cleanup = 0;
        *updating = 0;
        return 1;
    }
    *phase = state.phase;
    *cleanup = state.cleanup;
    *updating = rdx_desktop_capture_updating(session.capture) == 1 ? 1 : 0;
    return 0;
}

void rdx_video_log_lifecycle(const char *line) {
    if (!line || !line[0]) return;
    os_log_t log = os_log_create("dev.panicisreal.rdx.host", "lifecycle");
    /* Fixed names and numbers, and for a refused tailscale lookup fixed words with paths of the
       lookup's own folders. Nothing of a device, an account or a peer, so they are logged as
       public. */
    os_log(log, "%{public}s", line);
}

static _Atomic uint64_t rdx_display_changes;
static void rdx_display_reconfigured(CGDirectDisplayID display, CGDisplayChangeSummaryFlags flags,
    void *context) {
    (void)display;
    (void)context;
    if (!(flags & kCGDisplayBeginConfigurationFlag)) {
        rdx_display_changes++;
        dispatch_async(dispatch_get_main_queue(), ^{
            RDXVideoDelegate *session = rdxActiveSession;
            if (session && !session.stopping && !session.finished) {
                if ([session turnDisplays]) {
                    [session syncCaptureControls:session.poll(session.context)];
                }
            }
        });
    }
}

uint64_t rdx_video_display_changes(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{ CGDisplayRegisterReconfigurationCallback(rdx_display_reconfigured, NULL); });
    return rdx_display_changes;
}

uint32_t rdx_video_display_list(rdx_video_display *displays, uint32_t capacity) {
    if (![NSThread isMainThread] || !displays) return 0;
    CGDirectDisplayID active[32];
    uint32_t found = 0;
    if (CGGetActiveDisplayList(32, active, &found) != kCGErrorSuccess) return 0;
    uint32_t count = 0;
    for (uint32_t i = 0; i < found && count < capacity; i++) {
        CGDirectDisplayID display = active[i];
        if (CGDisplayMirrorsDisplay(display) != kCGNullDirectDisplay) continue;
        uint32_t pixelWidth = 0, pixelHeight = 0;
        CGRect bounds = CGDisplayBounds(display);
        CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(display);
        if (!uuid || !rdx_desktop_display_pixels(display, &pixelWidth, &pixelHeight) ||
            !isfinite(bounds.origin.x) || !isfinite(bounds.origin.y) ||
            bounds.size.width < 1 || bounds.size.height < 1 ||
            bounds.size.width > UINT32_MAX || bounds.size.height > UINT32_MAX ||
            fabs(bounds.origin.x) > INT32_MAX || fabs(bounds.origin.y) > INT32_MAX) {
            if (uuid) CFRelease(uuid);
            continue;
        }
        CFUUIDBytes bytes = CFUUIDGetUUIDBytes(uuid);
        CFRelease(uuid);
        rdx_video_display *entry = &displays[count++];
        *entry = (rdx_video_display){0};
        entry->display_id = display;
        entry->flags = (CGDisplayIsMain(display) ? RDX_VIDEO_DISPLAY_MAIN : 0) |
            (CGDisplayIsBuiltin(display) ? RDX_VIDEO_DISPLAY_BUILT_IN : 0) |
            (CGDisplayIsInMirrorSet(display) ? RDX_VIDEO_DISPLAY_MIRRORED : 0);
        memcpy(entry->key, &bytes, sizeof(entry->key));
        entry->pixel_width = pixelWidth;
        entry->pixel_height = pixelHeight;
        entry->x = (int32_t)lround(bounds.origin.x);
        entry->y = (int32_t)lround(bounds.origin.y);
        entry->width = (uint32_t)lround(bounds.size.width);
        entry->height = (uint32_t)lround(bounds.size.height);
        entry->refresh_hz = rdx_display_max_fps(display);
        entry->rotation = (uint32_t)lround(CGDisplayRotation(display)) % 360;
    }
    return count;
}

uint32_t rdx_video_capture_fps(uint32_t display_id, uint32_t library_max_fps) {
    return rdx_capture_frame_rate(rdx_display_max_fps(display_id), library_max_fps,
        rdx_capture_high_rate_enabled());
}

uint32_t rdx_video_session_release(void *owner) {
    if (![NSThread isMainThread] || !owner) return 1;
    RDXVideoDelegate *session = (__bridge RDXVideoDelegate *)owner;
    if (!session.finished || session.capture) return 1;
    if (rdxActiveSession == session) rdxActiveSession = nil;
    [session stopInputWake];
    (void)CFBridgingRelease(owner);
    return 0;
}

@interface RDXHostDelegate : NSObject <NSApplicationDelegate, NSMenuDelegate>
@property(nonatomic) void *context;
@property(nonatomic) rdx_host_poll tick;
@property(nonatomic) rdx_permission_action action;
@property(nonatomic) rdx_video_stop stop;
@property(nonatomic) rdx_video_stop disconnect;
@property(nonatomic, strong) NSTimer *timer;
@property(nonatomic, strong) RDXPermissionGuide *guide;
@property(nonatomic, strong) NSStatusItem *statusItem;
@property(nonatomic, strong) NSMenu *statusMenu;
@property(nonatomic) BOOL isMenuOpen;
@property(nonatomic) BOOL isMenuClosing;
@property(nonatomic) BOOL wasStopping;
/* The permission guide's phase as the last tick gave it. */
@property(nonatomic) uint32_t lastPermissionPhase;
@property(nonatomic) BOOL isLeaving;
@property(nonatomic, strong) NSMenuItem *status;
@property(nonatomic, strong) NSMenuItem *setup;
@property(nonatomic, strong) NSMenuItem *connection;
@property(nonatomic, strong) NSMenuItem *micStatus;
@property(nonatomic, strong) NSMenuItem *disconnectItem;
@property(nonatomic, strong) NSMenuItem *mainStatus;
@property(nonatomic, strong) NSMenuItem *mainSetup;
@property(nonatomic, strong) NSMenuItem *mainConnection;
@property(nonatomic, strong) NSMenuItem *mainMicStatus;
@property(nonatomic, strong) NSMenuItem *mainDisconnect;
@property(nonatomic, strong) id<NSObject> hostingActivity;
@property(nonatomic, strong) id<NSObject> sessionActivity;
/* The notice on this Mac's screen while it is viewed through RDX. */
@property(nonatomic, strong) RDXViewingNotice *notice;
@end

/* Who the viewing notice names, by the tick's bits, in rdx_words::viewing::Viewer::ALL's
   order: the owner's device comes first, then a browser, then a guest (as `shown` there). */
static NSInteger viewingNoticeViewer(uint32_t flags) {
    if (flags & RDX_HOST_TICK_CONNECTED) return (flags & RDX_HOST_TICK_LAN_PEER) ? 1 : 0;
    if (flags & RDX_HOST_TICK_WEB) return 2;
    if (flags & RDX_HOST_TICK_GUEST) return (flags & RDX_HOST_TICK_GUEST_INPUT) ? 4 : 3;
    return RDXViewingNoticeNone;
}

@implementation RDXHostDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    self.guide = [[RDXPermissionGuide alloc] initWithContext:self.context action:self.action
        adapters:rdx_permission_adapters()];
    __weak RDXHostDelegate *weakSelf = self;
    self.notice = [[RDXViewingNotice alloc] initWithDisconnect:^{
        [weakSelf disconnectSession:nil];
    }];
    self.statusItem = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
    self.statusItem.button.title = @"RDX";
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"RDX Host"];
    menu.autoenablesItems = NO;
    self.status = [menu addItemWithTitle:@"Checking access" action:NULL keyEquivalent:@""];
    self.status.enabled = NO;
    self.setup = [menu addItemWithTitle:@"Open permission setup" action:@selector(openSetup:) keyEquivalent:@","];
    self.setup.target = self;
    self.connection = [menu addItemWithTitle:@"" action:NULL keyEquivalent:@""];
    self.connection.enabled = NO;
    self.connection.hidden = YES;
    self.micStatus = [menu addItemWithTitle:@"" action:NULL keyEquivalent:@""];
    self.micStatus.enabled = NO;
    self.micStatus.hidden = YES;
    self.disconnectItem = [menu addItemWithTitle:@"Disconnect" action:@selector(disconnectSession:)
        keyEquivalent:@""];
    self.disconnectItem.target = self;
    self.disconnectItem.hidden = YES;
    [menu addItem:NSMenuItem.separatorItem];
    NSMenuItem *stop = [menu addItemWithTitle:@"Stop hosting" action:@selector(stopHosting:) keyEquivalent:@"q"];
    stop.target = self;
    self.statusItem.menu = menu;
    NSMenu *main = [[NSMenu alloc] initWithTitle:@""];
    NSMenuItem *application = [main addItemWithTitle:@"RDX Host" action:NULL keyEquivalent:@""];
    application.submenu = [menu copy];
    self.mainStatus = [application.submenu itemAtIndex:0];
    self.mainSetup = [application.submenu itemAtIndex:1];
    self.mainConnection = [application.submenu itemAtIndex:2];
    self.mainMicStatus = [application.submenu itemAtIndex:3];
    self.mainDisconnect = [application.submenu itemAtIndex:4];
    NSApp.mainMenu = main;
    /* After the copy, so only the status item's menu reports opening and closing. */
    menu.delegate = self;
    self.statusMenu = menu;
    /* Keep an idle Mac reachable for paired devices; lid close and explicit sleep still apply.
       Idle-sleep prevention alone leaves the host open to App Nap, which defers this process's
       timers (the 20 ms tick that completes a stop, among them) once it sits idle with no
       window; user-initiated is what opts out of it. */
    self.hostingActivity = [NSProcessInfo.processInfo
        beginActivityWithOptions:NSActivityUserInitiated
        reason:@"RDX Host is waiting for paired devices to connect."];
    self.timer = [NSTimer timerWithTimeInterval:0.02 target:self
        selector:@selector(advance:) userInfo:nil repeats:YES];
    /* A little slack lets the system fold the tick into other wakeups when it can. */
    self.timer.tolerance = 0.005;
    [[NSRunLoop mainRunLoop] addTimer:self.timer forMode:NSRunLoopCommonModes];
    [[NSRunLoop mainRunLoop] addTimer:self.timer forMode:NSModalPanelRunLoopMode];
    [self advance:nil];
}
- (void)advance:(NSTimer *)timer {
    (void)timer;
    if (self.isLeaving) {
        [self leaveRunLoop];
        return;
    }
    RDXPermissionView view = {0};
    uint32_t flags = self.tick(self.context, &view);
    BOOL stopping = (flags & RDX_HOST_TICK_STOPPING) != 0;
    if (stopping && !self.wasStopping) [self closeMenu];
    self.wasStopping = stopping;
    [self.guide applyView:view];
    self.lastPermissionPhase = view.phase;
    [self explainStuckCapture:flags];
    BOOL allowed = view.screen.status == RDXPermissionAllowed && view.control.status == RDXPermissionAllowed;
    BOOL uncertain = view.phase == RDXPermissionCleanupUncertain;
    self.status.title = uncertain ? @"Cleanup is not confirmed"
        : view.disabled ? @"Hosting is stopping" : allowed ? @"Access allowed" : @"Permissions needed";
    self.setup.title = uncertain ? @"Show cleanup status" : @"Open permission setup";
    self.setup.enabled = (uncertain || (!view.disabled && !allowed)) && !self.guide.requestInFlight;
    self.mainStatus.title = self.status.title;
    self.mainStatus.enabled = NO;
    self.mainSetup.title = self.setup.title;
    self.mainSetup.enabled = self.setup.enabled;
    [self showSession:flags];
    if ((flags & RDX_HOST_TICK_SHUTDOWN) && !self.guide.requestInFlight) {
        [self endActivities];
        [self.guide close];
        self.isLeaving = YES;
        [self leaveRunLoop];
    }
}
/* While the RDX menu is open, AppKit runs the main thread in the menu's tracking loop. The
   20 ms timer still fires there (it is in the common modes), but [NSApp stop:] takes effect
   only once the click that opened the menu has been handled, that is once the menu closes,
   and the host keeps its instance until then: a stop waited for the person to close the
   menu, and the commands that stop the host gave up first. A stop closes the menu instead,
   when it begins and again when the host leaves its run loop. */
- (void)closeMenu {
    if (!self.isMenuOpen) return;
    /* Logged once for each opening; the cancel is repeated until the menu has closed. */
    if (!self.isMenuClosing) rdx_video_log_lifecycle("stop closed_menu");
    self.isMenuClosing = YES;
    [self.statusMenu cancelTrackingWithoutAnimation];
}
/* Asked again on every tick until [NSApp run] returns: a menu's tracking loop that is still
   ending can take the event that lets the run loop see the stop. */
- (void)leaveRunLoop {
    [self closeMenu];
    if (self.statusItem && !self.isMenuOpen) {
        [NSStatusBar.systemStatusBar removeStatusItem:self.statusItem];
        self.statusItem = nil;
    }
    [NSApp stop:nil];
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined
        location:NSZeroPoint modifierFlags:0 timestamp:0 windowNumber:0 context:nil
        subtype:0 data1:0 data2:0] atStart:YES];
}
/* After [NSApp run] has returned. */
- (void)didLeaveRunLoop {
    [self.notice close];
    [self.timer invalidate];
    self.timer = nil;
    if (self.statusItem) [NSStatusBar.systemStatusBar removeStatusItem:self.statusItem];
    self.statusItem = nil;
    [self endActivities];
}
- (void)menuWillOpen:(NSMenu *)menu {
    (void)menu;
    self.isMenuOpen = YES;
    self.isMenuClosing = NO;
}
- (void)menuDidClose:(NSMenu *)menu {
    (void)menu;
    self.isMenuOpen = NO;
    self.isMenuClosing = NO;
}
/* The guide's cleanup notice asks to keep the host open, which holds only while input may
   still be held. When capture alone is stuck, stopping the host is what ends it. */
- (void)explainStuckCapture:(uint32_t)flags {
    if (!(flags & RDX_HOST_TICK_CAPTURE_STUCK) || !self.guide.notice) return;
    NSString *notice = (flags & RDX_HOST_TICK_CAPTURE_RECOVERING)
        ? @"Screen capture did not stop cleanly. RDX Host restarts itself shortly to end it. Stop hosting in the RDX menu ends it now."
        : @"Screen capture did not stop cleanly. Stopping RDX Host ends it: choose Stop hosting in the RDX menu, or run rdx host down.";
    if (![self.guide.notice.stringValue isEqualToString:notice]) self.guide.notice.stringValue = notice;
}
- (void)showSession:(uint32_t)flags {
    BOOL connected = (flags & RDX_HOST_TICK_CONNECTED) != 0;
    /* The owner's session wins the screen, so a guest is shown only without one. */
    BOOL web = !connected && (flags & RDX_HOST_TICK_WEB) != 0;
    BOOL guest = !connected && !web && (flags & RDX_HOST_TICK_GUEST) != 0 && rdxGuestTitle;
    BOOL sessionActive = connected || (flags & (RDX_HOST_TICK_WEB | RDX_HOST_TICK_GUEST)) != 0;
    BOOL micLive = sessionActive && (flags & RDX_HOST_TICK_MIC_LIVE) != 0;
    NSString *peer = (flags & RDX_HOST_TICK_LAN_PEER) ? @"a paired LAN device" : @"a device on your tailnet";
    NSString *baseTitle = connected ? @"RDX \u25CF Connected" : web ? @"RDX \u25CF Web session" : guest ? rdxGuestTitle : @"RDX";
    NSString *title = micLive ? [baseTitle stringByAppendingString:@" \u00B7 Mic"] : baseTitle;
    if (![self.statusItem.button.title isEqualToString:title]) self.statusItem.button.title = title;
    NSUInteger may = ((flags & RDX_HOST_TICK_GUEST_INPUT) ? 1 : 0) | ((flags & RDX_HOST_TICK_GUEST_SOUND) ? 2 : 0);
    NSString *guestLine = rdxGuestLines[may];
    self.connection.title = connected ? [@"Connected: " stringByAppendingString:peer] : web ? @"Connected from the web, through your RDX account" : guest ? guestLine : @"";
    for (NSMenuItem *item in @[self.connection, self.mainConnection]) item.hidden = !connected && !guest && !web;
    BOOL showMicLine = micLive && rdxMicLiveLine != nil;
    self.micStatus.title = showMicLine ? rdxMicLiveLine : @"";
    self.mainMicStatus.title = self.micStatus.title;
    self.mainMicStatus.enabled = NO;
    for (NSMenuItem *item in @[self.micStatus, self.mainMicStatus]) item.hidden = !showMicLine;
    for (NSMenuItem *item in @[self.disconnectItem, self.mainDisconnect]) item.hidden = !connected;
    self.mainConnection.title = self.connection.title;
    self.mainConnection.enabled = NO;
    [self.notice showViewer:viewingNoticeViewer(flags) micActive:micLive];
    if (sessionActive && !self.sessionActivity) {
        self.sessionActivity = rdx_begin_session_activity(@"A remote viewer is connected to RDX Host.");
    } else if (!sessionActive && self.sessionActivity) {
        [NSProcessInfo.processInfo endActivity:self.sessionActivity];
        self.sessionActivity = nil;
    }
}
- (void)endActivities {
    if (self.sessionActivity) [NSProcessInfo.processInfo endActivity:self.sessionActivity];
    if (self.hostingActivity) [NSProcessInfo.processInfo endActivity:self.hostingActivity];
    self.sessionActivity = nil;
    self.hostingActivity = nil;
}
- (void)disconnectSession:(id)sender {
    (void)sender;
    self.disconnect(self.context);
    [self advance:nil];
}
- (void)openSetup:(id)sender {
    (void)sender;
    [self.guide performAction:RDXPermissionReveal];
}
- (void)stopHosting:(id)sender {
    (void)sender;
    self.stop(self.context);
    [self advance:nil];
}
- (void)applicationDidBecomeActive:(NSNotification *)notification {
    (void)notification;
    [self.guide performAction:RDXPermissionRefresh];
}
/* System Settings asks the host to quit when Screen Recording is switched on for it (its
   Quit & Reopen), and the reopened copy of a background host ends at once, so a quit there used
   to end hosting. While the guide offers its restart (this host asked for Screen Recording and
   still reads it missing, or Accessibility needs a restart to apply), a plain quit takes that
   restart instead: the host comes back as itself, hosting, and reads the new grant. A quit that
   carries a reason (log out, restart, shut down, which loginwindow sends) and every quit outside
   that phase stop hosting, as before, so no host is started again while the session ends. */
static BOOL isPlainQuit(void) {
    NSAppleEventDescriptor *event = NSAppleEventManager.sharedAppleEventManager.currentAppleEvent;
    /* kAEQuitReason ('why?'), as AERegistry.h names it. */
    NSAppleEventDescriptor *reason = [event paramDescriptorForKeyword:'why?'];
    return event != nil && reason == nil;
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    if (self.lastPermissionPhase == RDXPermissionRestartOffered && !self.guide.requestInFlight
        && isPlainQuit()) {
        rdx_video_log_lifecycle("permission_restart from=quit");
        [self.guide performAction:RDXPermissionRestart];
        [self advance:nil];
        return NSTerminateCancel;
    }
    [self stopHosting:nil];
    return NSTerminateCancel;
}
@end

void rdx_host_app_set_guest_words(const char *title, const char *view_only, const char *input,
    const char *sound, const char *input_sound) {
    if (![NSThread isMainThread] || !title) return;
    const char *lines[4] = { view_only, input, sound, input_sound };
    NSString *read[4];
    for (int index = 0; index < 4; index++) {
        read[index] = lines[index] ? [NSString stringWithUTF8String:lines[index]] : nil;
        if (!read[index]) return;
    }
    NSString *t = [NSString stringWithUTF8String:title];
    if (!t) return;
    rdxGuestTitle = t;
    for (int index = 0; index < 4; index++) rdxGuestLines[index] = read[index];
}

void rdx_host_app_set_mic_words(const char *menu_mic_live) {
    if (![NSThread isMainThread] || !menu_mic_live) return;
    NSString *line = [NSString stringWithUTF8String:menu_mic_live];
    if (!line) return;
    rdxMicLiveLine = line;
}

int32_t rdx_run_host_app(void *context, rdx_host_poll tick, rdx_permission_action action,
    rdx_video_stop stop, rdx_video_stop disconnect) {
    if (![NSThread isMainThread] || !context || !tick || !action || !stop || !disconnect) return 1;
    if (!rdx_video_installation_allowed()) return 2;
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        __attribute__((objc_precise_lifetime)) RDXHostDelegate *delegate = [[RDXHostDelegate alloc] init];
        delegate.context = context;
        delegate.tick = tick;
        delegate.action = action;
        delegate.stop = stop;
        delegate.disconnect = disconnect;
        NSApp.delegate = delegate;
        [NSApp run];
        [delegate didLeaveRunLoop];
        NSApp.delegate = nil;
        return 0;
    }
}
