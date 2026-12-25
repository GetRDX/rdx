#ifndef RDX_VIDEO_SESSION_H
#define RDX_VIDEO_SESSION_H
#include "desktop_capture.h"
#include "permission_guide.h"
typedef uint32_t (*rdx_video_poll)(void *context);
typedef void (*rdx_video_stop)(void *context);

/* Runs on the main thread before capture drain. Geometry is NULL until RUNNING,
   after display invalidation, and while stopping. Nonzero requests session failure.
   draw_cursor starts at 1; the callback sets 0 while the viewer draws its own cursor. */
typedef uint32_t (*rdx_video_input_tick)(void *context, const rdx_desktop_geometry *geometry,
    int32_t *draw_cursor);
/* Applies queued input as soon as it arrives, on the main thread between timer ticks.
   Grants, expiry, and cursor sampling stay on input_tick. Nonzero requests session failure. */
typedef uint32_t (*rdx_video_input_drain)(void *context, const rdx_desktop_geometry *geometry);
/* Hands the context a +1 retained wake handle once, on the main thread. The context
   calls rdx_video_input_wake_signal from any thread after queueing input, and
   rdx_video_input_wake_release once. The session invalidates the source before it
   returns or is released, so later signals do nothing. */
typedef void (*rdx_video_input_wake_attach)(void *context, void *wake);
/* Returns 1 with the viewer's requested capture box when the timer tick should apply it
   (0 x 0 means native size); see rdx_desktop_capture_set_max_size. */
typedef int32_t (*rdx_video_viewport)(void *context, uint32_t *width, uint32_t *height);
/* Hands the context the capture's delivery-age summary, how early frames arrived before their
   presentation time (rdx_desktop_capture_delivery_latency), its sampling rate and the source its
   sound came from (RDX_DESKTOP_AUDIO_*) once, just before capture release. */
typedef void (*rdx_video_latency_report)(void *context, const rdx_latency_summary *delivery,
    const rdx_latency_summary *early, uint32_t capture_fps, uint32_t audio_source);
/* Hands the context the capture's sampling rate once it is chosen, before capture begins,
   so the sender can pace large captures for it. */
typedef void (*rdx_video_capture_rate)(void *context, uint32_t capture_fps);
/* The display turn of a session that follows displays (the display-switch design, section 5),
   on the main thread before each input tick and drain, with the capture handle (NULL before
   capture exists). Writes the display shown, 0 for none, and how many there are, 0 when the
   session does not follow displays. Nonzero requests session failure. */
typedef uint32_t (*rdx_video_display_turn)(void *context, rdx_desktop_capture *capture,
    uint32_t *position, uint32_t *count);
/* One active display that mirrors no other: its UUID as the key, kept in memory only, and
   numbers. Points have the main display's top-left at 0, 0; rotation is in degrees. */
enum { RDX_VIDEO_DISPLAY_MAIN = 1u << 0, RDX_VIDEO_DISPLAY_BUILT_IN = 1u << 1,
       RDX_VIDEO_DISPLAY_MIRRORED = 1u << 2 };
typedef struct {
    uint32_t display_id, flags;
    uint8_t key[16];
    uint32_t pixel_width, pixel_height;
    int32_t x, y;
    uint32_t width, height, refresh_hz, rotation;
} rdx_video_display;
/* Main thread. Writes up to capacity displays in the system's order and returns how many. */
uint32_t rdx_video_display_list(rdx_video_display *displays, uint32_t capacity);
/* How many display reconfigurations the system reported to this process. Main thread. */
uint64_t rdx_video_display_changes(void);
/* The rate capture samples display_id at (capture_rate.h), within library_max_fps, the highest
   rate the session takes (rdx_video_session_create). */
uint32_t rdx_video_capture_fps(uint32_t display_id, uint32_t library_max_fps);
/* Writes one numbers-only os_log line (dev.panicisreal.rdx.host, category latency):
   capture delivery and input stages, then `stages`, which the caller formats as
   space-separated `<name> count=N p50=N p90=N max=N` groups and `<name>=N` scalars. */
void rdx_video_log_latency(const rdx_latency_summary *delivery, const rdx_latency_summary *input,
    uint64_t unmatched_inputs, const char *stages);
/* Writes one more numbers-only line in the same category and grammar holding only `stages`;
   the Direct media stages use it, just before rdx_video_log_latency, because os_log truncates
   a message beyond about 1 KB. */
void rdx_video_log_latency_stages(const char *stages);
/* 1 when this host may answer the Direct media capability (docs/direct.md §2.7): a
   development build whose RDXDirectMedia user default is absent or true. Release hosts
   return 0. Any thread. */
int32_t rdx_video_direct_media_allowed(void);
/* Development hosts: copies the RDXDirectMediaFault user default as NUL-terminated UTF-8
   into out and returns its length; 0 when it is absent, not a string, does not fit, or on
   release hosts. Any thread. */
size_t rdx_video_direct_media_fault(char *out, size_t capacity);
void rdx_video_input_wake_signal(void *wake);
void rdx_video_input_wake_release(void *wake);
/* Writes one os_log line (dev.panicisreal.rdx.host, category direct_media) with a fixed
   Direct media note: text and counts only, never an address. */
void rdx_video_log_direct_media(const char *note);
/* 1 when this process runs from the stable installed bundle. */
int32_t rdx_video_installation_allowed(void);
/* A desktop session on the main thread. Poll bits: authenticated, stop requested and worker
   exited. library_max_fps is the highest rate the session takes, up to RDX_CAPTURE_MAX_FPS
   (see capture_rate.h). pixel is NULL unless this host serves Direct sessions; it is installed
   before capture begins, with frame_context as its context (docs/direct.md §8.2, §13.4), and
   capture copies no bytes for anything else. audio_source is the sound source capture is asked
   for (rdx_desktop_capture_set_audio_source): RDX_DESKTOP_AUDIO_TAP asks for the Core Audio
   tap; any other value keeps ScreenCaptureKit's sound. pixel_format is what the stream delivers
   (rdx_desktop_capture_set_pixel_format). */
void *rdx_video_session_create(void *context, void *frame_context,
    rdx_video_poll poll, rdx_video_stop stop,
    rdx_desktop_audio_callback audio, rdx_video_input_tick input_tick,
    rdx_video_input_drain input_drain, rdx_video_input_wake_attach attach_input_wake,
    rdx_video_viewport viewport, rdx_video_latency_report latency_report,
    rdx_video_capture_rate capture_rate, uint32_t library_max_fps,
    rdx_desktop_pixel_callback pixel, rdx_video_display_turn display_turn, uint32_t audio_source,
    uint32_t pixel_format);
/* Tick bits are finished, operation failed, and cleanup uncertain. */
uint32_t rdx_video_session_tick(void *owner);
uint32_t rdx_video_session_release(void *owner);
/* Host tick bits are shutdown confirmed, attention required, an authenticated session
   connected, and that session's peer joined over paired LAN rather than Tailscale.
   disconnect ends the current session and keeps hosting. The app holds an idle system
   sleep assertion while hosting and an idle display sleep assertion while connected. */
int32_t rdx_run_host_app(void *context, rdx_host_poll tick, rdx_permission_action action,
    rdx_video_stop stop, rdx_video_stop disconnect);
/* Main thread, before rdx_run_host_app: the menu's words for a guest that is in (the status
   item's title, and the line for a guest that may only watch, one that may use the pointer,
   one that may hear this Mac's sound, and one that may do both), UTF-8, copied. Tick bits 7,
   8 and 9 say a guest is in, that it has input and that it was offered sound. */
void rdx_host_app_set_guest_words(const char *title, const char *view_only, const char *input,
    const char *sound, const char *input_sound);
/* Main thread, before rdx_run_host_app: menu status line when a remote microphone is live
   (rdx_words::mic::HOST_MENU_MIC_LIVE), UTF-8, copied. Tick bit 11 says a remote mic is live. */
void rdx_host_app_set_mic_words(const char *menu_mic_live);
#endif
