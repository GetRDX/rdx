#ifndef RDX_CURSOR_OBSERVER_H
#define RDX_CURSOR_OBSERVER_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

enum { RDX_CURSOR_UNCHANGED = 0, RDX_CURSOR_CHANGED = 1, RDX_CURSOR_UNAVAILABLE = 2,
       RDX_CURSOR_WRONG_THREAD = 3 };
/* Pixel dimensions and hotspot of the rendered image; scale is pixels per point (1..4). */
typedef struct {
    uint64_t hash;
    uint32_t width, height, hotspot_x, hotspot_y, scale;
    size_t png_length;
} rdx_cursor_image;
/* Main thread only. Renders the system's current cursor at the backing scale of the screen
   under the pointer and hashes the pixels, hotspot, and scale. Returns UNCHANGED when the
   hash equals known_hash (pass has_known = 0 when none is known). CHANGED fills image and
   writes at most capacity PNG bytes. UNAVAILABLE means no cursor image could be read, it has no
   visible pixel, or it exceeds 256 pixels per axis or capacity; the caller shows its default cursor. */
uint32_t rdx_cursor_sample(int32_t has_known, uint64_t known_hash, uint8_t *png, size_t capacity,
    rdx_cursor_image *image);
/* Whether every pixel of a premultiplied RGBA image is fully transparent. */
int32_t rdx_cursor_is_blank(const uint8_t *rgba, size_t pixels);
#ifdef __cplusplus
}
#endif
#endif
