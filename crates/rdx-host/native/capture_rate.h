#ifndef RDX_CAPTURE_RATE_H
#define RDX_CAPTURE_RATE_H
#include <stdbool.h>
#include <stdint.h>

/* The rate the H.264 level fit and every host without a fast display use. */
#define RDX_CAPTURE_STANDARD_FPS 60u
/* A display whose refresh reaches this is sampled at its refresh; slower ones at RDX_CAPTURE_STANDARD_FPS. */
#define RDX_CAPTURE_FAST_DISPLAY_FPS 120u
/* The highest ScreenCaptureKit sampling rate the host asks for: the highest max_fps of the quality controls. */
#define RDX_CAPTURE_MAX_FPS 240u

/* The ScreenCaptureKit sampling rate: the captured display's refresh when it reaches
   RDX_CAPTURE_FAST_DISPLAY_FPS, capped by max_fps and RDX_CAPTURE_MAX_FPS. max_fps is the
   media library's frame-rate limit in a session beside a WebRTC peer (60 when the library does
   not report one) and RDX_CAPTURE_MAX_FPS in a Direct session without one. Slower displays,
   older libraries, and hosts that turned the high rate off keep RDX_CAPTURE_STANDARD_FPS. The
   level fit stays at RDX_CAPTURE_STANDARD_FPS whatever this returns; the Direct encoders lower
   the rate of a picture too large for the level at this rate (capture_level.h). */
static inline uint32_t rdx_capture_frame_rate(uint32_t display_max_fps,
    uint32_t max_fps, bool high_rate) {
    if (!high_rate || display_max_fps < RDX_CAPTURE_FAST_DISPLAY_FPS ||
        max_fps <= RDX_CAPTURE_STANDARD_FPS)
        return RDX_CAPTURE_STANDARD_FPS;
    uint32_t rate = display_max_fps < max_fps ? display_max_fps : max_fps;
    return rate < RDX_CAPTURE_MAX_FPS ? rate : RDX_CAPTURE_MAX_FPS;
}
#endif
