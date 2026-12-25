#ifndef RDX_DESKTOP_CAPTURE_SIZE_H
#define RDX_DESKTOP_CAPTURE_SIZE_H
#include "desktop_capture.h"
#include "capture_size_rules.h"

/* What a session captures for the viewer's box and the quality scale, with the session's capture config: the box to
   give capture (rdx_desktop_capture_set_max_size), native fitted into the viewer's box alone, and what is captured.
   Returns 1, or 0 with *plan unchanged when rdx_capture_size_for_quality fails. Any thread; defined in
   desktop_capture.m. */
typedef struct { rdx_capture_size box, fit, capture; } rdx_capture_quality_plan;
int32_t rdx_desktop_capture_quality_plan(uint32_t native_width, uint32_t native_height, uint32_t box_width,
    uint32_t box_height, uint32_t long_edge_permille, rdx_capture_quality_plan *plan);
#endif
