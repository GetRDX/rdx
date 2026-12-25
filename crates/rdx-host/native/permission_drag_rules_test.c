#include "permission_drag_rules.h"
#include <assert.h>
#include <math.h>
#include <stdio.h>
#include <string.h>

static bool same_rect(rdx_drag_rect rect, double x, double y, double width, double height) {
    return rect.x == x && rect.y == y && rect.width == width && rect.height == height;
}

/* The panel names the pane each effect opens, and only Screen Recording and Accessibility get one. */
static void panel_service_checks(void) {
    assert(rdx_drag_service_for_effect(RDXPermissionRequestScreen) == RDX_DRAG_SERVICE_SCREEN);
    assert(rdx_drag_service_for_effect(RDXPermissionOpenScreenSettings) == RDX_DRAG_SERVICE_SCREEN);
    assert(rdx_drag_service_for_effect(RDXPermissionRequestAccessibility) == RDX_DRAG_SERVICE_ACCESSIBILITY);
    assert(rdx_drag_service_for_effect(RDXPermissionOpenAccessibilitySettings) == RDX_DRAG_SERVICE_ACCESSIBILITY);
    assert(rdx_drag_service_for_effect(RDXPermissionRequestEventPosting) == RDX_DRAG_SERVICE_NONE);
    assert(rdx_drag_service_for_effect(RDXPermissionOpenLocalNetworkSettings) == RDX_DRAG_SERVICE_NONE);
    assert(strcmp(rdx_drag_pane_url(RDX_DRAG_SERVICE_SCREEN),
        "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture") == 0);
    assert(strcmp(rdx_drag_pane_url(RDX_DRAG_SERVICE_ACCESSIBILITY),
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility") == 0);
    assert(rdx_drag_pane_url(RDX_DRAG_SERVICE_NONE) == NULL);
}

/* The window list's top-left frames become AppKit's bottom-left ones against the main display's height. */
static void flip_checks(void) {
    assert(same_rect(rdx_drag_flip((rdx_drag_rect){100, 50, 700, 600}, 1117), 100, 467, 700, 600));
    /* A display above the main one has negative window-list y and lands above the main display's height. */
    assert(same_rect(rdx_drag_flip((rdx_drag_rect){0, -1080, 1920, 1080}, 1117), 0, 1117, 1920, 1080));
}

/* Beside System Settings: right of it if the panel fits, else left, else the screen's centre-right. */
static void place_checks(void) {
    const rdx_drag_rect visible = {0, 0, 1728, 1080};
    rdx_drag_rect frame = {0};
    const rdx_drag_rect settings = {200, 300, 700, 600};
    assert(rdx_drag_place(&settings, visible, 300, 200, &frame) == RDX_DRAG_PLACED_RIGHT);
    /* Just right of it, tops level. */
    assert(same_rect(frame, 200 + 700 + RDX_DRAG_GAP, 700, 300, 200));

    const rdx_drag_rect right_edge = {1100, 300, 600, 600};
    assert(rdx_drag_place(&right_edge, visible, 300, 200, &frame) == RDX_DRAG_PLACED_LEFT);
    assert(same_rect(frame, 1100 - RDX_DRAG_GAP - 300, 700, 300, 200));

    /* Settings filling the screen leaves no side: the centre-right of the screen. */
    const rdx_drag_rect wide = {100, 100, 1600, 900};
    assert(rdx_drag_place(&wide, visible, 300, 200, &frame) == RDX_DRAG_PLACED_FALLBACK);
    assert(same_rect(frame, 1728 - 300 - RDX_DRAG_MARGIN, 440, 300, 200));
    assert(rdx_drag_place(NULL, visible, 300, 200, &frame) == RDX_DRAG_PLACED_FALLBACK);
    assert(same_rect(frame, 1728 - 300 - RDX_DRAG_MARGIN, 440, 300, 200));

    /* A Settings window whose top is above the screen's usable top keeps the panel on the screen. */
    const rdx_drag_rect tall = {200, 600, 700, 600};
    assert(rdx_drag_place(&tall, visible, 300, 200, &frame) == RDX_DRAG_PLACED_RIGHT);
    assert(same_rect(frame, 912, 880, 300, 200));

    /* On a second screen, frames keep that screen's origin. */
    const rdx_drag_rect second = {-1920, 0, 1920, 1050};
    const rdx_drag_rect on_second = {-1800, 200, 700, 600};
    assert(rdx_drag_place(&on_second, second, 300, 200, &frame) == RDX_DRAG_PLACED_RIGHT);
    assert(same_rect(frame, -1100 + RDX_DRAG_GAP, 600, 300, 200));

    /* A Settings frame that is empty, not a number, or off this screen says nothing of where Settings is. */
    const rdx_drag_rect empty = {200, 300, 0, 0};
    const rdx_drag_rect not_a_number = {NAN, 300, 700, 600};
    const rdx_drag_rect elsewhere = {3000, 300, 700, 600};
    assert(rdx_drag_place(&empty, visible, 300, 200, &frame) == RDX_DRAG_PLACED_FALLBACK);
    assert(rdx_drag_place(&not_a_number, visible, 300, 200, &frame) == RDX_DRAG_PLACED_FALLBACK);
    assert(rdx_drag_place(&elsewhere, visible, 300, 200, &frame) == RDX_DRAG_PLACED_FALLBACK);
    assert(same_rect(frame, 1728 - 300 - RDX_DRAG_MARGIN, 440, 300, 200));
}

int main(void) {
    panel_service_checks();
    flip_checks();
    place_checks();
    printf("permission drag checks passed\n");
    return 0;
}
