#ifndef RDX_STILL_CAPTURE_H
#define RDX_STILL_CAPTURE_H

/* One still of what a session may show, as a PNG at the target's backing pixels, for a session that settled `stills`
   (docs/superpowers/specs/2026-11-03-native-screenshot-design.md, "The host"; docs/macos-host.md, "Native stills").
   Every channel builds it. A still is taken with SCScreenshotManager, which came with macOS 14: below that nothing is
   taken and every capture answers unavailable. */

#include <stddef.h>
#include <stdint.h>
#include "desktop_capture.h"

#ifdef __cplusplus
extern "C" {
#endif

/* How one still ended. */
enum {
    /* *png holds *length bytes of a PNG of *width by *height pixels; free it with rdx_still_free. */
    RDX_STILL_CAPTURED = 0,
    /* No still can be taken here: a macOS before 14, or no Screen Recording grant. Nothing was asked of the person. */
    RDX_STILL_UNAVAILABLE = 1,
    /* Nothing is there to show: the display or the application's window is gone, or ScreenCaptureKit says it has no
       display or window list or nothing to capture, as where nothing is shown (the login window). */
    RDX_STILL_NOT_SHOWN = 2,
    /* ScreenCaptureKit failed otherwise (an error listing content or taking the picture), gave no usable picture, or
       the picture could not be encoded. */
    RDX_STILL_FAILED = 3,
    /* ScreenCaptureKit did not answer within RDX_STILL_WAIT_MS; whatever it answers later is dropped. */
    RDX_STILL_TIMED_OUT = 4,
    /* The picture would be wider or taller than RDX_STILL_MAX_SIDE pixels, or its PNG longer than max_bytes. */
    RDX_STILL_TOO_LARGE = 5,
};

/* How long one capture waits for ScreenCaptureKit, from the call. */
enum { RDX_STILL_WAIT_MS = 10000 };
/* The longest side a still may have, in pixels. */
enum { RDX_STILL_MAX_SIDE = 16384 };

/* What a capture of the application window a session shows needs, copied on the main thread
   (rdx_desktop_capture_still_window) so that the capture's own thread reads no state of the main thread: the
   application's process, the display its window is on, the part of the window the stream shows in points from that
   display's top-left, and the display's pixels per point. */
typedef struct {
    int32_t process_id;
    uint32_t display_id;
    double x, y, width, height;
    double scale;
} rdx_still_window;

/* A display of this Mac as the main thread found it (rdx_still_find_display), so that the capture's own thread asks
   CoreGraphics nothing of displays: its id and its backing pixels then. */
typedef struct {
    uint32_t display_id;
    uint32_t width, height;
} rdx_still_display;

/* 1 where stills can be taken (macOS 14 or later), 0 otherwise. It does not look at the Screen Recording grant,
   which rdx_still_allowed checks as each still starts. Any thread. */
int32_t rdx_still_available(void);

/* Main thread, as each still starts. 1 while RDX Host holds the Screen Recording grant
   (CGPreflightScreenCaptureAccess, which never asks for it); 0 without it, and off the main thread. */
int32_t rdx_still_allowed(void);

/* Main thread, as a still of displays starts. 1 with `display` written for the active display whose UUID
   (CGDisplayCreateUUIDFromDisplayID's bytes) is `key`, at its backing pixels (rdx_desktop_display_pixels); 0 when no
   active display has that key or its pixels cannot be read, and off the main thread, with `display` untouched. */
int32_t rdx_still_find_display(const uint8_t key[16], rdx_still_display *display);

/* Main thread. RDX_DESKTOP_OK with the window's state while `capture` shows an application's window (its state is
   SHOWN and the stream runs); RDX_DESKTOP_BUSY while it shows none, RDX_DESKTOP_INVALID for a capture of a display or
   no arguments, RDX_DESKTOP_WRONG_THREAD off the main thread. */
uint32_t rdx_desktop_capture_still_window(rdx_desktop_capture *capture, rdx_still_window *window);

/* The display the main thread found, matched by its id among the displays ScreenCaptureKit lists now (NOT_SHOWN when
   it is gone), at the pixels found, without the pointer and without RDX Host's viewing notice. */
int32_t rdx_still_capture_display(const rdx_still_display *display, size_t max_bytes, uint8_t **png, size_t *length,
    uint32_t *width, uint32_t *height);

/* The application's windows on its display, as the session's stream filters them, cropped to the part shown, at
   the shown part's size in points times the scale, rounded; without the pointer. */
int32_t rdx_still_capture_window(const rdx_still_window *window, size_t max_bytes, uint8_t **png, size_t *length,
    uint32_t *width, uint32_t *height);

/* Both captures: sRGB, 8 bits a component, encoded with ImageIO. Each blocks the calling thread for at most about
   RDX_STILL_WAIT_MS and the encoding after it, so it is never called on the main thread or a session's thread. They
   ask only ScreenCaptureKit, and draw and encode the picture; what they need of CoreGraphics' displays and of the
   grant was read on the main thread before. *png, *length, *width and *height are written only for CAPTURED. */

/* Frees a PNG a capture gave; NULL does nothing. Any thread. */
void rdx_still_free(uint8_t *png);

#ifdef __cplusplus
}
#endif

#endif
