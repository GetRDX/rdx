#ifndef RDX_CAPTURE_SIZE_RULES_H
#define RDX_CAPTURE_SIZE_RULES_H
/* The rules that size a host's capture, shared by the macOS host and the Windows host (the Windows Direct host
   design, §4.4): pure C that includes nothing of either OS, so both compile this one copy.
   desktop_capture_size_test.c is its one test. */
#include <stdbool.h>
#include <stdint.h>
#include "capture_level.h"

/* The most a capture may be, per axis, and how often it samples. */
typedef struct { uint32_t max_width, max_height, fps; } rdx_desktop_capture_config;

typedef struct { uint32_t width, height; } rdx_capture_size;

/* Fits the full display without upscaling. Failure leaves output unchanged. */
static inline bool rdx_capture_size_fit(uint32_t source_width, uint32_t source_height,
    const rdx_desktop_capture_config *config, rdx_capture_size *output) {
    if (!config || !output || source_width < 2 || source_height < 2 ||
        config->max_width < 2 || config->max_height < 2 ||
        config->max_width > 8192 || config->max_height > 8192 ||
        (uint64_t)config->max_width * config->max_height > 16 * 1024 * 1024 ||
        config->fps < 1 || config->fps > 60) return false;

    /* Keep each axis within 4096, below the Annex A 16 * sqrt(8 * MaxFS) axis limit. */
    uint32_t max_width = config->max_width < 4096 ? config->max_width : 4096;
    uint32_t max_height = config->max_height < 4096 ? config->max_height : 4096;
    uint32_t width = source_width < max_width ? source_width : max_width;
    uint64_t height = (uint64_t)width * source_height / source_width;
    if (height > max_height) {
        height = max_height;
        width = (uint32_t)(height * source_width / source_height);
    }
    width &= ~1u;
    height &= ~UINT64_C(1);
    while (width >= 2 && height >= 2) {
        uint64_t blocks = ((width + 15u) / 16u) * ((height + 15u) / 16u);
        if (blocks <= RDX_CAPTURE_MAX_FRAME_BLOCKS &&
            blocks * config->fps <= RDX_CAPTURE_MAX_BLOCK_RATE) {
            *output = (rdx_capture_size){width, (uint32_t)height};
            return true;
        }
        width -= 2;
        height = ((uint64_t)width * source_height / source_width) & ~UINT64_C(1);
    }
    return false;
}

/* Healthy viewport floor: a viewer asking for less keeps at least this long edge, or the
   display's if smaller. Kept at 960 px across macOS/Windows/Linux because hosts re-apply the
   composed box through rdx_capture_size_for_viewport (rdx-direct-media's 640 px severe-congestion
   rung requires a separate floor-aware quality box API before hosts drop below 960 px). */
#define RDX_VIEWPORT_MIN_LONG_EDGE 960u
#define RDX_VIEWPORT_MAX_EDGE 16384u

/* Fits the display into the viewer's requested box in device pixels; 0 x 0 asks for the
   native size and a single zero edge fails. The box never raises the size above native or
   the config, and never lowers the fitted long edge below RDX_VIEWPORT_MIN_LONG_EDGE
   (or the display's long edge if smaller), whatever the box's aspect ratio.
   Failure leaves output unchanged. */
static inline bool rdx_capture_size_for_viewport(uint32_t source_width, uint32_t source_height,
    uint32_t box_width, uint32_t box_height, const rdx_desktop_capture_config *config,
    rdx_capture_size *output) {
    if (!config || source_width < 2 || source_height < 2 || (box_width == 0) != (box_height == 0))
        return false;
    rdx_desktop_capture_config box = *config;
    if (box_width) {
        if (box_width > RDX_VIEWPORT_MAX_EDGE) box_width = RDX_VIEWPORT_MAX_EDGE;
        if (box_height > RDX_VIEWPORT_MAX_EDGE) box_height = RDX_VIEWPORT_MAX_EDGE;
        uint64_t source_long = source_width > source_height ? source_width : source_height;
        uint64_t floor_long = source_long < RDX_VIEWPORT_MIN_LONG_EDGE ? source_long :
            RDX_VIEWPORT_MIN_LONG_EDGE;
        /* The display's long edge after fitting into the box, per axis. */
        uint64_t by_width = (uint64_t)box_width * source_long / source_width;
        uint64_t by_height = (uint64_t)box_height * source_long / source_height;
        if ((by_width < by_height ? by_width : by_height) < floor_long) {
            box_width = (uint32_t)((source_width * floor_long + source_long - 1) / source_long);
            box_height = (uint32_t)((source_height * floor_long + source_long - 1) / source_long);
        }
        if (box_width < box.max_width) box.max_width = box_width < 2 ? 2 : box_width;
        if (box_height < box.max_height) box.max_height = box_height < 2 ? 2 : box_height;
    }
    return rdx_capture_size_fit(source_width, source_height, &box, output);
}

/* The creation bound of a session's capture (video_session.m), each axis. */
#define RDX_CAPTURE_SESSION_MAX_EDGE 3840u

/* The viewer's box under the quality scale (quality controls, "Resolution"): per axis the smaller of the box and the
   display's pixels times long_edge_permille / 1000, at least one pixel; the display's pixels stand for the box 0 x 0,
   and 1000 leaves the box as it is, 0 x 0 included. *box is what to give capture as the viewer's box, and *output its
   fit by rdx_capture_size_for_viewport, so the floor, the level limits and no upscaling hold unchanged. A scale
   outside 1..1000, a single zero edge or a failed fit fails and leaves both outputs unchanged. */
static inline bool rdx_capture_size_for_quality(uint32_t source_width, uint32_t source_height,
    uint32_t box_width, uint32_t box_height, uint32_t long_edge_permille,
    const rdx_desktop_capture_config *config, rdx_capture_size *box, rdx_capture_size *output) {
    if (!box || !output || long_edge_permille < 1 || long_edge_permille > 1000 ||
        (box_width == 0) != (box_height == 0)) return false;
    rdx_capture_size composed = {box_width, box_height};
    if (long_edge_permille < 1000) {
        uint64_t scaled_width = (uint64_t)source_width * long_edge_permille / 1000;
        uint64_t scaled_height = (uint64_t)source_height * long_edge_permille / 1000;
        uint32_t width = box_width ? box_width : source_width;
        uint32_t height = box_height ? box_height : source_height;
        composed.width = scaled_width < width ? (uint32_t)scaled_width : width;
        composed.height = scaled_height < height ? (uint32_t)scaled_height : height;
        if (composed.width < 1) composed.width = 1;
        if (composed.height < 1) composed.height = 1;
    }
    rdx_capture_size fitted;
    if (!rdx_capture_size_for_viewport(source_width, source_height, composed.width, composed.height, config,
            &fitted)) return false;
    *box = composed;
    *output = fitted;
    return true;
}
#endif
