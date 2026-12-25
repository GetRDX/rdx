/* The Linux host's capture plan for its Direct sessions (docs/direct.md §23.4): the same rules as a Mac's and a
   Windows host's, from the one copy in capture_size_rules.h, which is pure C and is compiled here as C. */
#include "capture_size_rules.h"

typedef struct { rdx_capture_size box, fit, capture; } rdx_linux_capture_plan;

/* As the Windows host's rdx_win_capture_quality_plan (rdx-win-desktop's capture_size.c), with the config a session
   captures with: at most RDX_CAPTURE_SESSION_MAX_EDGE per axis, fitted to the level limits at 60 frames a second.
   Returns 1, or 0 with *plan unchanged when rdx_capture_size_for_quality fails. Any thread. */
int32_t rdx_linux_capture_quality_plan(uint32_t native_width, uint32_t native_height, uint32_t box_width,
    uint32_t box_height, uint32_t long_edge_permille, rdx_linux_capture_plan *plan) {
    const rdx_desktop_capture_config config = {RDX_CAPTURE_SESSION_MAX_EDGE, RDX_CAPTURE_SESSION_MAX_EDGE, 60u};
    rdx_linux_capture_plan planned;
    if (!plan || !rdx_capture_size_for_viewport(native_width, native_height, box_width, box_height, &config,
            &planned.fit) ||
        !rdx_capture_size_for_quality(native_width, native_height, box_width, box_height, long_edge_permille,
            &config, &planned.box, &planned.capture)) return 0;
    *plan = planned;
    return 1;
}
