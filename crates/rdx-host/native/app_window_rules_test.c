#include "app_window_rules.h"
#include <assert.h>
#include <stdio.h>

static bool same_rect(rdx_app_rect left, double x, double y, double width, double height) {
    return left.x == x && left.y == y && left.width == width && left.height == height;
}

/* What capture shows of the window: the part on its display, display-local for sourceRect and
   global for input. */
static void source_checks(void) {
    const rdx_app_rect main_display = {0, 0, 1728, 1117};
    rdx_app_rect local, shown;
    assert(rdx_app_window_source((rdx_app_rect){100, 80, 800, 600}, main_display, &local, &shown));
    assert(same_rect(local, 100, 80, 800, 600) && same_rect(shown, 100, 80, 800, 600));
    /* A window hanging off the right and bottom edges shows only its part on the display. */
    assert(rdx_app_window_source((rdx_app_rect){1500, 1000, 800, 600}, main_display, &local, &shown));
    assert(same_rect(local, 1500, 1000, 228, 117) && same_rect(shown, 1500, 1000, 228, 117));
    /* On a display left of the main one, sourceRect is from that display's own corner. */
    const rdx_app_rect left_display = {-1920, -200, 1920, 1080};
    assert(rdx_app_window_source((rdx_app_rect){-1800, -100, 640, 480}, left_display, &local, &shown));
    assert(same_rect(local, 120, 100, 640, 480) && same_rect(shown, -1800, -100, 640, 480));
    /* A window on another display, or a sliver of one, shows nothing and leaves both unchanged. */
    rdx_app_rect untouched = {1, 2, 3, 4};
    local = shown = untouched;
    assert(!rdx_app_window_source((rdx_app_rect){2000, 100, 800, 600}, main_display, &local, &shown));
    assert(!rdx_app_window_source((rdx_app_rect){1727, 100, 800, 600}, main_display, &local, &shown));
    assert(same_rect(local, 1, 2, 3, 4) && same_rect(shown, 1, 2, 3, 4));
}

/* The stream's size: the shown part in backing pixels, fitted into the viewer's box by the
   display's own rules. */
static void output_checks(void) {
    const rdx_desktop_capture_config config = {3840, 3840, 60};
    rdx_capture_size size = {0};
    const rdx_app_rect window = {100, 80, 800, 600};
    assert(rdx_app_window_output(window, 2.0, 0, 0, &config, &size));
    assert(size.width == 1600 && size.height == 1200);
    /* A viewer showing it at its own size gets its pixels, never more. */
    assert(rdx_app_window_output(window, 2.0, 1600, 1200, &config, &size));
    assert(size.width == 1600 && size.height == 1200);
    assert(rdx_app_window_output(window, 2.0, 3200, 2400, &config, &size));
    assert(size.width == 1600 && size.height == 1200);
    /* A smaller viewer scales it down, as it would a display, to the 960-pixel floor. */
    assert(rdx_app_window_output(window, 2.0, 800, 600, &config, &size));
    assert(size.width == 960 && size.height == 720);
    /* A window larger than capture may be is held to the creation bound. */
    assert(rdx_app_window_output((rdx_app_rect){0, 0, 2560, 1440}, 2.0, 0, 0, &config, &size));
    assert(size.width == 3840 && size.height == 2160);
    size = (rdx_capture_size){7, 9};
    assert(!rdx_app_window_output(window, 0.0, 0, 0, &config, &size));
    assert(size.width == 7 && size.height == 9);
}

/* The window a viewer asks for in points: that size, at most the display's, kept on the display. */
static void points_checks(void) {
    const rdx_app_rect display = {0, 0, 1728, 1117};
    rdx_app_rect target = {0};
    assert(rdx_app_window_for_points((rdx_app_rect){100, 80, 800, 600}, display, 1200, 700, &target));
    assert(same_rect(target, 100, 80, 1200, 700));
    /* Growing near an edge moves the window back onto the display. */
    assert(rdx_app_window_for_points((rdx_app_rect){1200, 900, 400, 200}, display, 1200, 700, &target));
    assert(same_rect(target, 528, 417, 1200, 700));
    /* A size larger than the display gives the display's size at its corner. */
    assert(rdx_app_window_for_points((rdx_app_rect){100, 80, 800, 600}, display, 3840, 2160, &target));
    assert(same_rect(target, 0, 0, 1728, 1117));
    /* On a display left of the main one, the window stays where it is on that display. */
    const rdx_app_rect left_display = {-1920, -200, 1920, 1080};
    assert(rdx_app_window_for_points((rdx_app_rect){-1800, -100, 640, 480}, left_display, 800, 601, &target));
    assert(same_rect(target, -1800, -100, 800, 601));
    /* No size resizes nothing. */
    target = (rdx_app_rect){1, 2, 3, 4};
    assert(!rdx_app_window_for_points((rdx_app_rect){100, 80, 800, 600}, display, 0, 600, &target));
    assert(!rdx_app_window_for_points((rdx_app_rect){100, 80, 800, 600}, display, 1200, 0, &target));
    assert(same_rect(target, 1, 2, 3, 4));
}

/* A viewer point lands on the shown window, never past its far edges. */
static void point_checks(void) {
    const rdx_app_rect shown = {-1800, -100, 640, 480};
    double x = 0, y = 0;
    assert(rdx_app_window_point(shown, 0, 0, &x, &y));
    assert(x == -1800 && y == -100);
    assert(rdx_app_window_point(shown, 65535, 65535, &x, &y));
    assert(x < -1160 && x > -1161 && y < 380 && y > 379);
    assert(rdx_app_window_point(shown, 32768, 32768, &x, &y));
    assert(x > -1481 && x < -1479 && y > 139 && y < 141);
    x = y = 5;
    assert(!rdx_app_window_point((rdx_app_rect){0, 0, 0, 480}, 10, 10, &x, &y));
    assert(x == 5 && y == 5);
}

/* Where a pointer event may land: the window as it is now on its display, nothing while it is not on screen or not
   on that display, whatever part the picture still shows. */
static void reach_checks(void) {
    const rdx_app_rect display = {0, 0, 1728, 1117};
    rdx_app_rect reach = {1, 2, 3, 4};
    assert(rdx_app_window_reach((rdx_app_rect){100, 80, 800, 600}, display, true, &reach));
    assert(same_rect(reach, 100, 80, 800, 600));
    assert(rdx_app_window_reach((rdx_app_rect){1500, 1000, 800, 600}, display, true, &reach));
    assert(same_rect(reach, 1500, 1000, 228, 117));
    /* Minimised or hidden: the window list keeps its frame, but nothing of it may be clicked. */
    assert(!rdx_app_window_reach((rdx_app_rect){100, 80, 800, 600}, display, false, &reach));
    assert(same_rect(reach, 0, 0, 0, 0));
    /* Dragged wholly onto another display. */
    reach = (rdx_app_rect){1, 2, 3, 4};
    assert(!rdx_app_window_reach((rdx_app_rect){2000, 80, 800, 600}, display, true, &reach));
    assert(same_rect(reach, 0, 0, 0, 0));
    /* The far edges are outside, and an empty reach holds nothing. */
    const rdx_app_rect window = {100, 80, 800, 600};
    assert(rdx_app_rect_contains(window, 100, 80));
    assert(rdx_app_rect_contains(window, 899.5, 679.5));
    assert(!rdx_app_rect_contains(window, 900, 300) && !rdx_app_rect_contains(window, 300, 680));
    assert(!rdx_app_rect_contains(window, 99.9, 300));
    assert(!rdx_app_rect_contains((rdx_app_rect){0, 0, 0, 0}, 0, 0));
    /* The picture still shows the window where it was before a move: a point on its left part lands where the
       window no longer is. */
    const rdx_app_rect shown = {100, 80, 800, 600};
    assert(rdx_app_window_reach((rdx_app_rect){500, 80, 800, 600}, display, true, &reach));
    double x = 0, y = 0;
    assert(rdx_app_window_point(shown, 1000, 30000, &x, &y));
    assert(!rdx_app_rect_contains(reach, x, y));
    assert(rdx_app_window_point(shown, 60000, 30000, &x, &y));
    assert(rdx_app_rect_contains(reach, x, y));
}

/* Which window above the target takes a pointer event from it: another application's visible window on its own
   layer or a higher one. The Dock (layer 20) and Notification Centre (21) each list one window the size of the
   display above every application window, so they cannot say where their icons are and must not swallow every click;
   the 1920 x 30 menu bar (24) is a smaller window and does cover its strip. */
static void cover_checks(void) {
    const rdx_app_rect display = {0, 0, 1920, 1080}, panel = {100, 80, 400, 300}, menu_bar = {0, 0, 1920, 30};
    /* Another application's window in front, on the same layer, covers the point it holds and no other. */
    assert(rdx_app_window_covers(0, 501, 0, 777, 1.0, panel, display, 200, 200));
    assert(!rdx_app_window_covers(0, 501, 0, 777, 1.0, panel, display, 600, 200));
    /* The application's own windows and fully transparent ones never do. */
    assert(!rdx_app_window_covers(0, 501, 0, 501, 1.0, panel, display, 200, 200));
    assert(!rdx_app_window_covers(0, 501, 0, 777, 0.0, panel, display, 200, 200));
    assert(!rdx_app_window_covers(0, 501, 3, 501, 1.0, panel, display, 200, 200));
    /* A floating panel of another application, on a higher layer, covers the point it holds. */
    assert(rdx_app_window_covers(0, 501, 3, 777, 1.0, panel, display, 200, 200));
    assert(!rdx_app_window_covers(0, 501, 3, 777, 1.0, panel, display, 600, 200));
    /* So does the menu bar on its strip, and nowhere below it. */
    assert(rdx_app_window_covers(0, 501, 24, 92, 1.0, menu_bar, display, 200, 10));
    assert(!rdx_app_window_covers(0, 501, 24, 92, 1.0, menu_bar, display, 200, 40));
    /* The Dock and Notification Centre, across the whole display on higher layers, do not. */
    assert(!rdx_app_window_covers(0, 501, 20, 90, 1.0, display, display, 200, 200));
    assert(!rdx_app_window_covers(0, 501, 21, 91, 1.0, display, display, 200, 200));
    assert(!rdx_app_window_covers(0, 501, 21, 91, 1.0, (rdx_app_rect){-100, -100, 2200, 1300}, display, 200, 200));
    /* A window across the whole display on the target's own layer is a full-screen application's and does cover. */
    assert(rdx_app_window_covers(0, 501, 0, 777, 1.0, display, display, 200, 200));
    /* A window on a lower layer never covers. */
    assert(!rdx_app_window_covers(3, 501, 0, 777, 1.0, panel, display, 200, 200));
    assert(!rdx_app_window_covers(0, 501, -1, 777, 1.0, panel, display, 200, 200));
    /* A target on a floating layer is covered by windows on that layer, not by ordinary ones. */
    assert(rdx_app_window_covers(3, 501, 3, 777, 1.0, panel, display, 200, 200));
    /* A value that is not usable covers. */
    assert(rdx_app_window_covers(0, 501, 0, 777, NAN, panel, display, 200, 200));
    assert(rdx_app_window_covers(0, 501, 0, 777, 1.0, (rdx_app_rect){NAN, 0, 10, 10}, display, 200, 200));
    assert(rdx_app_window_covers(0, 501, 20, 90, 1.0, display, (rdx_app_rect){NAN, 0, 10, 10}, 200, 200));
}

/* Whether a window sits inside the usable area, which a window moved partly out of it is brought back to. */
static void within_checks(void) {
    const rdx_app_rect usable = {0, 30, 1920, 950};
    assert(rdx_app_rect_within((rdx_app_rect){100, 80, 800, 600}, usable));
    assert(rdx_app_rect_within(usable, usable));
    /* Half a point of slack, no more: a window the system rounds to the pixel is still inside. */
    assert(rdx_app_rect_within((rdx_app_rect){0, 29.5, 1920, 950.5}, usable));
    assert(!rdx_app_rect_within((rdx_app_rect){0, 29, 1920, 950}, usable));
    /* Under the Dock, under the menu bar, past a side, and not a number. */
    assert(!rdx_app_rect_within((rdx_app_rect){100, 500, 800, 600}, usable));
    assert(!rdx_app_rect_within((rdx_app_rect){100, 0, 800, 600}, usable));
    assert(!rdx_app_rect_within((rdx_app_rect){1500, 80, 800, 600}, usable));
    assert(!rdx_app_rect_within((rdx_app_rect){NAN, 80, 800, 600}, usable));
    assert(!rdx_app_rect_within((rdx_app_rect){100, 80, 800, 600}, (rdx_app_rect){0, NAN, 1920, 950}));
}

/* A window dragged down under the Dock reaches only as far as the usable area ends. */
static void usable_reach_checks(void) {
    const rdx_app_rect usable = {0, 30, 1920, 950};
    rdx_app_rect reach = {0};
    assert(rdx_app_window_reach((rdx_app_rect){200, 500, 800, 700}, usable, true, &reach));
    assert(same_rect(reach, 200, 500, 800, 480));
    assert(rdx_app_rect_contains(reach, 300, 970));
    assert(!rdx_app_rect_contains(reach, 300, 1000));
}

int main(void) {
    source_checks();
    output_checks();
    points_checks();
    point_checks();
    reach_checks();
    cover_checks();
    within_checks();
    usable_reach_checks();
    printf("app window checks passed\n");
    return 0;
}
