#ifndef RDX_PERMISSION_DRAG_RULES_H
#define RDX_PERMISSION_DRAG_RULES_H
/* The rules of the permission guide's help when System Settings opens at Screen Recording or Accessibility: which pane
   an effect opens and where the drag panel stands beside System Settings. Pure C; permission_drag_rules_test.c is its
   one test. */
#include "permission_guide.h"
#include <math.h>
#include <stdbool.h>
#include <stddef.h>

typedef enum {
    RDX_DRAG_SERVICE_NONE = 0,
    RDX_DRAG_SERVICE_SCREEN = 1,
    RDX_DRAG_SERVICE_ACCESSIBILITY = 2,
} rdx_drag_service;

/* The pane the drag panel helps with after an effect, Allow or Open Settings alike. */
static inline rdx_drag_service rdx_drag_service_for_effect(uint32_t effect) {
    switch (effect) {
        case RDXPermissionRequestScreen:
        case RDXPermissionOpenScreenSettings: return RDX_DRAG_SERVICE_SCREEN;
        case RDXPermissionRequestAccessibility:
        case RDXPermissionOpenAccessibilitySettings: return RDX_DRAG_SERVICE_ACCESSIBILITY;
        default: return RDX_DRAG_SERVICE_NONE;
    }
}

/* The System Settings pane where the service is switched on. */
static inline const char *rdx_drag_pane_url(rdx_drag_service service) {
    switch (service) {
        case RDX_DRAG_SERVICE_SCREEN:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
        case RDX_DRAG_SERVICE_ACCESSIBILITY:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
        default: return NULL;
    }
}

/* AppKit screen points: the main display's bottom-left at 0, 0 and y growing up. */
typedef struct { double x, y, width, height; } rdx_drag_rect;

/* Between the panel and System Settings, and between the panel and the screen's edge when it stands alone. */
#define RDX_DRAG_GAP 12.0
#define RDX_DRAG_MARGIN 24.0

typedef enum {
    RDX_DRAG_PLACED_RIGHT = 0,
    RDX_DRAG_PLACED_LEFT = 1,
    RDX_DRAG_PLACED_FALLBACK = 2,
} rdx_drag_placement;

/* A window-list frame (top-left of the main display at 0, 0, y growing down) in AppKit points. */
static inline rdx_drag_rect rdx_drag_flip(rdx_drag_rect window, double main_height) {
    return (rdx_drag_rect){window.x, main_height - window.y - window.height, window.width, window.height};
}

static inline bool rdx_drag_rect_usable(rdx_drag_rect rect) {
    return isfinite(rect.x) && isfinite(rect.y) && isfinite(rect.width) && isfinite(rect.height) &&
        rect.width >= 1 && rect.height >= 1;
}

static inline bool rdx_drag_rects_meet(rdx_drag_rect a, rdx_drag_rect b) {
    return a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height;
}

/* Where a width x height panel stands on the screen whose usable area is `visible`: just right of `settings` (System
   Settings' frame, NULL when it was not found) with their tops level, else just left of it, else, as when Settings is
   not found or not on this screen, at the screen's centre-right. The panel is always kept on the screen vertically. */
static inline rdx_drag_placement rdx_drag_place(const rdx_drag_rect *settings, rdx_drag_rect visible, double width,
    double height, rdx_drag_rect *frame) {
    double top = visible.y + visible.height - height;
    if (settings && rdx_drag_rect_usable(*settings) && rdx_drag_rects_meet(*settings, visible)) {
        double y = fmax(visible.y, fmin(settings->y + settings->height - height, top));
        double right = settings->x + settings->width + RDX_DRAG_GAP;
        if (right + width <= visible.x + visible.width) {
            *frame = (rdx_drag_rect){right, y, width, height};
            return RDX_DRAG_PLACED_RIGHT;
        }
        double left = settings->x - RDX_DRAG_GAP - width;
        if (left >= visible.x) {
            *frame = (rdx_drag_rect){left, y, width, height};
            return RDX_DRAG_PLACED_LEFT;
        }
    }
    double x = fmax(visible.x, visible.x + visible.width - width - RDX_DRAG_MARGIN);
    *frame = (rdx_drag_rect){x, fmax(visible.y, visible.y + (visible.height - height) / 2), width, height};
    return RDX_DRAG_PLACED_FALLBACK;
}
#endif
