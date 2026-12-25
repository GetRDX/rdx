#ifndef RDX_THUMBNAIL_CAPTURE_H
#define RDX_THUMBNAIL_CAPTURE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* How one picture of the main display for a thumbnail ended. */
enum {
    /* `pixels` holds *width by *height BGRA pixels, row after row with no padding. */
    RDX_THUMBNAIL_CAPTURED = 0,
    /* No picture can be taken here: a macOS before 14, no Screen Recording grant, or no main display. Nothing was
       asked of the person. */
    RDX_THUMBNAIL_UNAVAILABLE = 1,
    /* ScreenCaptureKit was asked and gave no usable picture. */
    RDX_THUMBNAIL_FAILED = 2,
    /* ScreenCaptureKit did not answer in time; whatever it answers later is dropped. */
    RDX_THUMBNAIL_TIMED_OUT = 3,
};

/* One still picture of the display whose ID is CGMainDisplayID(), without the pointer, scaled by ScreenCaptureKit so
   that its longer side is at most `max_edge` pixels, copied into `pixels` (`capacity` bytes; max_edge * max_edge * 4
   always suffices). Blocks the calling thread for at most about three seconds, so it is never called on the main
   thread or a session's thread. It never asks for Screen Recording: without the grant it answers unavailable. */
int32_t rdx_thumbnail_capture(uint32_t max_edge, uint8_t *pixels, size_t capacity, uint32_t *width,
    uint32_t *height);

#ifdef __cplusplus
}
#endif

#endif
