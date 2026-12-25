#ifndef RDX_CAPTURE_LEVEL_H
#define RDX_CAPTURE_LEVEL_H
/* The H.264 level every host encodes within (docs/direct.md §8.1), shared by the capture size rules
   (capture_size_rules.h) and both Direct encoders: plain C that C++ also compiles, since the Windows encoder
   (direct_encoder.cpp) includes it. capture_level_test.c is its test. */
#include <stdint.h>

/* H.264 Annex A level 6.2 MaxFS and MaxMBPS, enough for 8192x4352 at 120 frames per second and for every size a
   host captures (at most 3840 a side, capture_size_rules.h) at 240. */
#define RDX_CAPTURE_MAX_FRAME_BLOCKS 139264u
#define RDX_CAPTURE_MAX_BLOCK_RATE 16711680u

/* The highest rate, at most fps, at which pictures of width x height stay within RDX_CAPTURE_MAX_BLOCK_RATE: fps
   itself when they fit at fps, else the most whole frames a second that fit, and never below 1. A picture above
   RDX_CAPTURE_MAX_BLOCK_RATE / fps macroblocks (69 632 at 240) loses rate, never size. A zero fps or a zero edge
   bounds nothing and gives fps back. */
static inline uint32_t rdx_capture_level_fps(uint32_t width, uint32_t height, uint32_t fps) {
    uint64_t blocks = ((uint64_t)width + 15u) / 16u * (((uint64_t)height + 15u) / 16u);
    if (fps == 0 || blocks <= RDX_CAPTURE_MAX_BLOCK_RATE / fps) return fps;
    uint64_t fitting = RDX_CAPTURE_MAX_BLOCK_RATE / blocks;
    return fitting > 0 ? (uint32_t)fitting : 1u;
}
#endif
