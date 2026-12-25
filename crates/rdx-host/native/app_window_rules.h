#ifndef RDX_APP_WINDOW_RULES_H
#define RDX_APP_WINDOW_RULES_H
/* The rules of one application's window in place of the desktop, on a macOS host (docs/macos-host.md,
   "One application's window"): what part of the window capture shows, at what size, which window size a viewer asks
   for in points, and where its pointer lands. Pure C; app_window_rules_test.c is its one test. Rectangles are in points with
   the main display's top-left at 0, 0 and y growing down, as CGDisplayBounds and ScreenCaptureKit give them. */
#include "capture_size_rules.h"
#include <math.h>

typedef struct { double x, y, width, height; } rdx_app_rect;

/* Less than this many points of the window on its display, per axis, shows nothing. */
#define RDX_APP_WINDOW_MIN_POINTS 2.0

static inline bool rdx_app_rect_finite(rdx_app_rect rect) {
    return isfinite(rect.x) && isfinite(rect.y) && isfinite(rect.width) && isfinite(rect.height) &&
        isfinite(rect.x + rect.width) && isfinite(rect.y + rect.height);
}

/* The part of `window` on `display` that capture shows: *local from the display's top-left, for the stream's
   sourceRect, and *shown in global points, for input. False when less than RDX_APP_WINDOW_MIN_POINTS remain on an
   axis or a value is not finite; both outputs are then unchanged. */
static inline bool rdx_app_window_source(rdx_app_rect window, rdx_app_rect display, rdx_app_rect *local,
    rdx_app_rect *shown) {
    if (!local || !shown || !rdx_app_rect_finite(window) || !rdx_app_rect_finite(display)) return false;
    double left = fmax(window.x, display.x), top = fmax(window.y, display.y);
    double right = fmin(window.x + window.width, display.x + display.width);
    double bottom = fmin(window.y + window.height, display.y + display.height);
    if (!(right - left >= RDX_APP_WINDOW_MIN_POINTS && bottom - top >= RDX_APP_WINDOW_MIN_POINTS)) return false;
    *shown = (rdx_app_rect){left, top, right - left, bottom - top};
    *local = (rdx_app_rect){left - display.x, top - display.y, right - left, bottom - top};
    return true;
}

/* The stream's size for the shown part: its backing pixels (points times `scale`, the display's pixels per point)
   fitted into the viewer's box as a display's would be (rdx_capture_size_for_viewport: 0 x 0 for native, never
   upscaled, the 960-pixel floor, the creation bound and the level limits). Failure leaves *output unchanged. */
static inline bool rdx_app_window_output(rdx_app_rect shown, double scale, uint32_t box_width,
    uint32_t box_height, const rdx_desktop_capture_config *config, rdx_capture_size *output) {
    if (!rdx_app_rect_finite(shown) || !isfinite(scale) || scale <= 0 || scale > 8) return false;
    double width = round(shown.width * scale), height = round(shown.height * scale);
    if (!(width >= 2 && height >= 2 && width <= RDX_VIEWPORT_MAX_EDGE && height <= RDX_VIEWPORT_MAX_EDGE))
        return false;
    return rdx_capture_size_for_viewport((uint32_t)width, (uint32_t)height, box_width, box_height, config, output);
}

/* The window a viewer asks for in points (APP_WINDOW_SIZE): that size, at most the display's, and the window keeps
   its top-left unless that would leave part of it off the display, when it moves back onto it. False for a zero edge
   or a value that is not usable; *target is then unchanged. */
static inline bool rdx_app_window_for_points(rdx_app_rect window, rdx_app_rect display, uint32_t width_pt,
    uint32_t height_pt, rdx_app_rect *target) {
    if (!target || width_pt == 0 || height_pt == 0 || !rdx_app_rect_finite(window) ||
        !rdx_app_rect_finite(display) || display.width < 1 || display.height < 1) return false;
    double width = fmin((double)width_pt, display.width);
    double height = fmin((double)height_pt, display.height);
    double x = fmax(fmin(window.x, display.x + display.width - width), display.x);
    double y = fmax(fmin(window.y, display.y + display.height - height), display.y);
    *target = (rdx_app_rect){x, y, width, height};
    return true;
}

/* A viewer point, 0..65535 on each axis of the picture, on the shown part in global points: 0 is its left or top
   edge and 65535 lands just inside its right or bottom edge, so no point falls outside the window. False, with both
   outputs unchanged, for a rectangle that is not finite or has no area. */
static inline bool rdx_app_window_point(rdx_app_rect shown, uint16_t x, uint16_t y, double *global_x,
    double *global_y) {
    if (!global_x || !global_y || !rdx_app_rect_finite(shown) || !(shown.width > 0 && shown.height > 0))
        return false;
    *global_x = fmin(shown.x + (double)x / UINT16_MAX * shown.width,
        nextafter(shown.x + shown.width, shown.x));
    *global_y = fmin(shown.y + (double)y / UINT16_MAX * shown.height,
        nextafter(shown.y + shown.height, shown.y));
    return true;
}
/* Where a pointer event may land: the window's frame as the window list gives it now, on the display capture shows
   (or on the part of it a caller passes as `display`, such as its usable area without the menu bar and the Dock).
   The picture can lag that frame (a refused or deferred update, a window moved off the display), so a point mapped
   onto the picture that falls outside the reach is dropped. *reach is empty (all zero) and the answer false when the
   window is not on screen (minimised or hidden) or too little of it is on the display. */
static inline bool rdx_app_window_reach(rdx_app_rect window, rdx_app_rect display, bool on_screen,
    rdx_app_rect *reach) {
    if (!reach) return false;
    rdx_app_rect local, shown;
    if (!on_screen || !rdx_app_window_source(window, display, &local, &shown)) {
        *reach = (rdx_app_rect){0, 0, 0, 0};
        return false;
    }
    *reach = shown;
    return true;
}

/* Whether the point lies in the rectangle, its left and top edges in and its right and bottom edges out. An empty
   rectangle holds nothing. */
static inline bool rdx_app_rect_contains(rdx_app_rect rect, double x, double y) {
    return rdx_app_rect_finite(rect) && rect.width > 0 && rect.height > 0 && isfinite(x) && isfinite(y) &&
        x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height;
}

/* Whether `inner` lies inside `outer`, to within half a point (the system rounds a window's frame to pixels). False
   for a value that is not finite. */
static inline bool rdx_app_rect_within(rdx_app_rect inner, rdx_app_rect outer) {
    const double slack = 0.5;
    return rdx_app_rect_finite(inner) && rdx_app_rect_finite(outer) &&
        inner.x >= outer.x - slack && inner.y >= outer.y - slack &&
        inner.x + inner.width <= outer.x + outer.width + slack &&
        inner.y + inner.height <= outer.y + outer.height + slack;
}

/* Whether a window in front of the target, on `layer`, owned by `owner`, with that alpha and bounds, takes a pointer
   event at x, y from the target on `target_layer` owned by `target_owner`, on `display`. Another application's window
   on the target's own layer or a higher one that holds the point and is not fully transparent does, except a screen-
   wide overlay on a higher layer: the Dock and Notification Centre each list one opaque window the size of the whole
   display above every application window, so such a window says nothing of where its content is, and counting it
   would drop every pointer event. A window on a lower layer never covers. A value that is not usable covers. */
static inline bool rdx_app_window_covers(int32_t target_layer, int32_t target_owner, int32_t layer, int32_t owner,
    double alpha, rdx_app_rect bounds, rdx_app_rect display, double x, double y) {
    if (!rdx_app_rect_finite(bounds) || !rdx_app_rect_finite(display) || !isfinite(alpha) || !isfinite(x) ||
        !isfinite(y)) return true;
    if (layer < target_layer || owner == target_owner || alpha <= 0) return false;
    if (layer > target_layer && rdx_app_rect_within(display, bounds)) return false;
    return rdx_app_rect_contains(bounds, x, y);
}
#endif
