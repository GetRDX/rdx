#ifndef RDX_DESKTOP_CAPTURE_H
#define RDX_DESKTOP_CAPTURE_H
#include <CoreVideo/CoreVideo.h>
#include <stddef.h>
#include <stdint.h>
#include "capture_size_rules.h"
#include "stage_latency.h"
#ifdef __cplusplus
extern "C" {
#endif

typedef struct rdx_desktop_capture rdx_desktop_capture;
enum { RDX_DESKTOP_OK = 0, RDX_DESKTOP_INVALID = 1, RDX_DESKTOP_WRONG_THREAD = 2,
       RDX_DESKTOP_BUSY = 3 };
enum { RDX_DESKTOP_IDLE = 0, RDX_DESKTOP_ENUMERATING = 1, RDX_DESKTOP_STARTING = 2,
       RDX_DESKTOP_RUNNING = 3, RDX_DESKTOP_AWAITING_START = 4,
       RDX_DESKTOP_STOPPING = 5, RDX_DESKTOP_FINISHED = 6 };
enum { RDX_DESKTOP_ACTIVE = 0, RDX_DESKTOP_STOPPED = 1, RDX_DESKTOP_UNAVAILABLE = 2,
       RDX_DESKTOP_FAILED = 3, RDX_DESKTOP_FIRST_FRAME_TIMEOUT = 4 };
enum { RDX_DESKTOP_CLEANUP_PENDING = 0, RDX_DESKTOP_CLEANUP_CONFIRMED = 1,
       RDX_DESKTOP_CLEANUP_UNCERTAIN = 2 };
typedef struct { uint32_t phase, outcome, cleanup; } rdx_desktop_capture_state;
/* pixel_width and pixel_height are native backing pixels; x, y, width, and height are
   global display points used for input. */
typedef struct {
    uint32_t display_id, pixel_width, pixel_height;
    uint64_t revision;
    double x, y, width, height, rotation;
} rdx_desktop_geometry;
/* Bytes are borrowed only during this serial output-queue callback. Copy before returning.
   Lifecycle functions must not be called here. Timestamps are monotonic microseconds. */
typedef void (*rdx_desktop_frame_callback)(void *context, const uint8_t *bytes,
    size_t length, size_t width, size_t height, size_t stride, int64_t timestamp_us);
/* Optional system audio, never microphone input. Samples are borrowed until return. With
   ScreenCaptureKit's sound the callback runs on the same serial queue as video; with the Core
   Audio tap (rdx_desktop_capture_set_audio_source) on the tap's own serial queue, never at
   the same time as another audio callback. Each callback has 960 signed 16-bit samples,
   480 interleaved left/right frames at 48000 Hz. Timestamp is the first frame's
   monotonic microsecond presentation time on the host clock, rising from block to block.
   Lifecycle calls are forbidden here. */
typedef void (*rdx_desktop_audio_callback)(void *context, const int16_t *samples,
    size_t sample_count, int64_t timestamp_us);
/* Runs on the main queue. Only FINISHED permits freeing context or releasing the handle.
   UNCERTAIN is nonterminal and may never recover. Keep context alive in that case. */
typedef void (*rdx_desktop_state_callback)(void *context, rdx_desktop_capture_state state);
/* All functions require the main thread. Each dimension is 1..8192 pixels, their product
   is at most 16 * 1024 * 1024 pixels, and fps is 1..60.
   Capture fits the display's native backing pixels to even dimensions without upscaling,
   at most 4096 pixels per axis and the H.264 level 6.2 macroblock limits. A fit smaller
   than 2x2 is unavailable. Input geometry retains the original display bounds.
   Create requires a NULL-initialized output handle and leaves it unchanged on failure.
   Caller checks installation identity before begin. Permission preflight never prompts.
   Callbacks must return normally without unwinding across this C boundary. */
uint32_t rdx_desktop_capture_create(const rdx_desktop_capture_config *config,
    rdx_desktop_frame_callback frame_callback, rdx_desktop_audio_callback audio_callback,
    rdx_desktop_state_callback state_callback,
    void *context, rdx_desktop_capture **capture);
uint32_t rdx_desktop_capture_begin(rdx_desktop_capture *capture);
uint32_t rdx_desktop_capture_stop(rdx_desktop_capture *capture);
uint32_t rdx_desktop_capture_snapshot(rdx_desktop_capture *capture, rdx_desktop_capture_state *state);
/* Native backing pixel size of a display in its current rotation. Returns 1 on success.
   Callable from any thread; it does not prompt. */
int32_t rdx_desktop_display_pixels(uint32_t display_id, uint32_t *width, uint32_t *height);
/* Sets the ScreenCaptureKit sampling rate, 1..RDX_CAPTURE_MAX_FPS (240) frames per second, before begin. The
   config's fps (1..60) still sizes capture within the H.264 level limits; without this
   call the stream samples at that fps. */
uint32_t rdx_desktop_capture_set_frame_rate(rdx_desktop_capture *capture, uint32_t fps);
/* Optional; set on the main thread before begin. Runs on the capture queue for every complete screen sample, before
   the frame callback, with the sample's IOSurface-backed BGRA pixel buffer (borrowed; retain to keep) and its
   presentation time on the host clock in microseconds. Returns nonzero when the frame callback should also run for
   this sample. While set, the stream's queue depth is 4, and the delivery-age sample is recorded for every sample
   whether or not the frame callback runs (§8.2). */
typedef int32_t (*rdx_desktop_pixel_callback)(void *context, CVPixelBufferRef pixels, int64_t timestamp_us);
uint32_t rdx_desktop_capture_set_pixel_callback(rdx_desktop_capture *capture, rdx_desktop_pixel_callback callback,
    void *context);
/* What the stream delivers (docs/direct.md §8.2). BGRA (the default) is sRGB BGRA for both callbacks. NV12 is for a
   session without a WebRTC peer and takes effect only with a pixel callback: the stream delivers 420v, sRGB through
   the BT.709 matrix in video range, every sample tagged so (BT.709 matrix and primaries, sRGB transfer function), and
   only the pixel callback sees it; the frame callback, which copies BGRA, runs for no sample whatever the pixel
   callback returns. Main thread, before begin: BUSY once begun, INVALID for another value. */
enum { RDX_DESKTOP_PIXELS_BGRA = 0, RDX_DESKTOP_PIXELS_NV12 = 1 };
uint32_t rdx_desktop_capture_set_pixel_format(rdx_desktop_capture *capture, uint32_t format);
/* Main thread, before or while running: switches the stream's pixel format dynamically (used to
   stream 420v NV12 for 4:2:0 codecs and switch to BGRA only when HEVC 4:4:4 is active). */
uint32_t rdx_desktop_capture_update_pixel_format(rdx_desktop_capture *capture, uint32_t format);
/* The development host user default RDXDirectCaptureNV12: 1 for the string "1", 0 for the string "0", -1 when absent
   or any other value, and -1 on a release host. Any thread. */
int32_t rdx_desktop_capture_nv12_preference(void);
/* Where a capture with an audio callback takes its sound from (issue 171). TAP_INTERRUPTED is
   the tap whose sound stopped during the session, as its close says (rdx_audio_tap_closed),
   known only once the capture finished. */
enum { RDX_DESKTOP_AUDIO_NONE = 0, RDX_DESKTOP_AUDIO_SCREEN_CAPTURE = 1, RDX_DESKTOP_AUDIO_TAP = 2,
       RDX_DESKTOP_AUDIO_TAP_INTERRUPTED = 3 };
/* Main thread, before begin: SCREEN_CAPTURE (the default) or TAP. TAP asks a development host
   for a Core Audio tap of this Mac's sound without this process's own (audio_tap.h); a tap
   that cannot be made, or does not start within 2 s, leaves the sound to ScreenCaptureKit,
   and the capture log says which source it took and why. A release host always takes
   ScreenCaptureKit's sound. BUSY once begun. */
uint32_t rdx_desktop_capture_set_audio_source(rdx_desktop_capture *capture, uint32_t source);
/* Main thread: the source the capture took its sound from, NONE before it decided or
   without an audio callback. */
uint32_t rdx_desktop_capture_audio_source(rdx_desktop_capture *capture);
/* The development host user default RDXDirectAudioTap: 1 for the string "1", -1 when
   absent, 0 for every other value; 0 on a release host. Any thread. */
int32_t rdx_desktop_audio_tap_preference(void);
/* Available only while RUNNING and the selected display geometry is unchanged. */
uint32_t rdx_desktop_capture_get_geometry(rdx_desktop_capture *capture, rdx_desktop_geometry *geometry);
/* Whether the capture draws the host cursor into frames (1, the default) or leaves it out
   because the viewer draws its own (0). Applies at start or to a RUNNING stream; a value
   the stream refuses is not retried until the other value is requested. */
uint32_t rdx_desktop_capture_set_cursor_visible(rdx_desktop_capture *capture, int32_t visible);
/* Cursor and size changes run as one configuration update at a time. Once a stop is
   requested they are only stored: no update is issued after the stop request, and a stop
   requested during an update waits for it to complete, at most 500 ms (capture_stop.h). A
   stop without a completion is reissued once after 3 s; cleanup is UNCERTAIN only when the
   reissued stop also has no completion 2 s later. */
/* Sizes the stream to the viewer's display area in device pixels, or to the native size for
   0 x 0 (see rdx_capture_size_for_viewport). Applies at start or to a RUNNING stream, one
   configuration update at a time, merged with cursor changes; an unchanged fitted size
   does nothing. Input geometry, including its revision, never changes. A single zero edge
   is INVALID; frames stay bounded by the creation config. */
uint32_t rdx_desktop_capture_set_max_size(rdx_desktop_capture *capture, uint32_t max_width,
    uint32_t max_height);
/* Main thread. 1 while a configuration update is in flight, 0 otherwise, -1 when called
   off the main thread or without a handle. For diagnostics. */
int32_t rdx_desktop_capture_updating(rdx_desktop_capture *capture);
/* The host clock in microseconds, the clock of the delivery ages below. Any thread. */
int64_t rdx_desktop_host_time_us(void);
/* How long frames took from their presentation time to reaching the capture callback (a frame
   that arrived before its presentation time counts as 0), and, in `early`, how long before its
   presentation time each such frame arrived. ScreenCaptureKit stamps a frame with the time the
   window server shows it, which can be later than the frame reaches the callback. */
uint32_t rdx_desktop_capture_delivery_latency(rdx_desktop_capture *capture,
    rdx_latency_summary *summary, rdx_latency_summary *early);
/* Following displays (the display-switch design, section 5, "macOS"). All on the main thread.
   rdx_desktop_capture_display: the display whose geometry capture holds, once the stream ran,
   until a stop; 0 otherwise. rdx_desktop_capture_follow_displays: a stream lost while no stop
   was requested waits for a re-point instead of ending capture; idempotent. */
uint32_t rdx_desktop_capture_display(rdx_desktop_capture *capture);
uint32_t rdx_desktop_capture_follow_displays(rdx_desktop_capture *capture);
/* Points the running capture at display_id, sampled at fps (1..RDX_CAPTURE_MAX_FPS), fitted into the box of
   rdx_desktop_capture_set_max_size, by updateContentFilter and updateConfiguration on the one
   stream or else by a new stream through the stop machine (capture_repoint.h). No sample of
   either display reaches the callbacks from here until the display's first. A newer call
   replaces an older one. BUSY while capture does not run or a stop was requested; INVALID for
   a display that is not online. */
uint32_t rdx_desktop_capture_repoint(rdx_desktop_capture *capture, uint32_t display_id, uint32_t fps);
enum { RDX_DESKTOP_REPOINT_NONE = 0, RDX_DESKTOP_REPOINT_PENDING = 1, RDX_DESKTOP_REPOINT_SHOWN = 2,
       RDX_DESKTOP_REPOINT_FAILED = 3 };
/* How the newest re-point stands. At the first call after the display's first sample passed,
   capture takes the display's geometry at a new revision, which input then follows; SHOWN
   writes it to geometry. FAILED when no way worked or the display went away meanwhile. */
uint32_t rdx_desktop_capture_repoint_state(rdx_desktop_capture *capture, rdx_desktop_geometry *geometry);
/* One application's window in place of the display (docs/macos-host.md, "One application's window"), for a session
   that settled `app-window`; development hosts only. All on the main thread.
   rdx_desktop_capture_set_app, before begin: capture opens the application of that bundle identifier (1 to 255 bytes
   of UTF-8) instead of showing the main display, waits for its first normal window and shows only the application's
   windows on that window's display. INVALID for no or a too long identifier and on a release host; BUSY once begun.
   rdx_desktop_capture_set_app_size: the size in points the viewer asks for the window, each edge 1..16384; the window
   is moved and sized by Accessibility once it runs (rdx_app_window_for_points), and a newer size replaces an older
   one. The viewer's box (rdx_desktop_capture_set_max_size) still fits the stream, and never resizes the window.
   rdx_desktop_capture_app_state: the window's state; its revision rises with each change, 0 before the first. An
   ENDED window is not shown again: capture keeps running until it is stopped, and ends as FAILED by itself when it
   is not stopped within 5 s. A capture that fails, or shows no frame in time, ends the window as CAPTURE_FAILED.
   Once a window ended, pointer events that reach it are dropped until capture has finished. INVALID for a capture
   that shows a display. */
enum { RDX_DESKTOP_APP_OPENING = 0, RDX_DESKTOP_APP_SHOWN = 1, RDX_DESKTOP_APP_ENDED = 2 };
/* Why an ENDED window ended: the APP_WINDOW_STATE reasons of rdx_input::app_window. */
enum { RDX_DESKTOP_APP_WINDOW_CLOSED = 1, RDX_DESKTOP_APP_QUIT = 2, RDX_DESKTOP_APP_OPEN_FAILED = 3,
       RDX_DESKTOP_APP_NO_WINDOW = 4, RDX_DESKTOP_APP_CAPTURE_FAILED = 5 };
typedef struct {
    uint64_t revision;
    uint32_t phase, reason;
    /* The part of the window shown, in points, and the display's pixels per point in hundredths; 0 until shown. */
    uint32_t width_pt, height_pt, scale_percent;
    /* The height of the window's title bar in points; 0 when not known. */
    uint32_t title_bar_pt;
    /* The window's title, UTF-8 of at most 255 bytes cut at a character's edge, NUL-terminated. */
    char title[256];
} rdx_desktop_app_state;
uint32_t rdx_desktop_capture_set_app(rdx_desktop_capture *capture, const char *bundle);
uint32_t rdx_desktop_capture_set_app_size(rdx_desktop_capture *capture, uint32_t width_pt, uint32_t height_pt);
uint32_t rdx_desktop_capture_app_state(rdx_desktop_capture *capture, rdx_desktop_app_state *state);
/* One application this Mac can open for such a session (rdx_video_app_list): its bundle identifier and name, UTF-8,
   NUL-terminated, and 1 when it runs now. */
typedef struct {
    char id[256];
    char name[256];
    uint32_t running;
} rdx_desktop_app;
/* Returns BUSY without consuming the handle unless FINISHED or never begun. */
uint32_t rdx_desktop_capture_release(rdx_desktop_capture *capture);
#ifdef __cplusplus
}
#endif
#endif
