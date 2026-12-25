/* The Windows host's capture plan (the Windows Direct host design, §4.4): the same rules as a Mac's, from the one
   copy in rdx-host's capture_size_rules.h, which is pure C and is compiled here as C. */
#include "../../rdx-host/native/capture_size_rules.h"

typedef struct { rdx_capture_size box, fit, capture; } rdx_win_capture_plan;

/* As the macOS host's rdx_desktop_capture_quality_plan (desktop_capture.m), with the config a session captures with:
   at most RDX_CAPTURE_SESSION_MAX_EDGE per axis, fitted to the level limits at 60 frames a second. Returns 1, or 0
   with *plan unchanged when rdx_capture_size_for_quality fails. Any thread. */
int32_t rdx_win_capture_quality_plan(uint32_t native_width, uint32_t native_height, uint32_t box_width,
    uint32_t box_height, uint32_t long_edge_permille, rdx_win_capture_plan *plan) {
    const rdx_desktop_capture_config config = {RDX_CAPTURE_SESSION_MAX_EDGE, RDX_CAPTURE_SESSION_MAX_EDGE, 60u};
    rdx_win_capture_plan planned;
    if (!plan || !rdx_capture_size_for_viewport(native_width, native_height, box_width, box_height, &config,
            &planned.fit) ||
        !rdx_capture_size_for_quality(native_width, native_height, box_width, box_height, long_edge_permille,
            &config, &planned.box, &planned.capture)) return 0;
    *plan = planned;
    return 1;
}
