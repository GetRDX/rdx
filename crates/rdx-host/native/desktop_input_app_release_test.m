#import "desktop_input.m"
#include <assert.h>
#include <stdio.h>

/* A single-app window's button releases (appWindowAim): every release the host posts is a cleanup
   (src/desktop_input.rs), and one that would land outside the window is let go where the pointer
   last went, not where the viewer's point maps. Needs no permission and never posts: it asks
   appWindowAim alone. Link desktop_capture.m and what it links (app_window.m) with it. */

static const uint32_t kDisplay = 7;
static const char kOwner = 0;

static rdx_desktop_input input_on_display(void) {
    rdx_desktop_input input = {0};
    input.geometry.display_id = kDisplay;
    input.geometry.width = 1920;
    input.geometry.height = 1080;
    input.last_point = CGPointMake(250, 200);
    return input;
}

static rdx_desktop_input_event event_of(uint32_t kind, uint32_t flags) {
    rdx_desktop_input_event event = {0};
    event.kind = kind;
    event.flags = flags;
    event.x = 65535;
    event.y = 65535;
    return event;
}

int main(void) {
    rdx_desktop_input input = input_on_display();
    /* The picture shows the window at 100, 100, 400 x 300; it is off screen now, so nothing is in reach. */
    rdx_app_window_publish(&kOwner, 42, 0, kDisplay, (rdx_app_rect){100, 100, 400, 300});
    rdx_app_window_reach_at(&kOwner, (rdx_app_rect){0, 0, 0, 0});
    const CGPoint mapped = CGPointMake(499, 399);

    rdx_desktop_input_event release = event_of(RDX_INPUT_BUTTON, RDX_INPUT_CLEANUP);
    CGPoint point = mapped;
    assert(appWindowAim(&input, &release, NO, YES, &point) == RDX_INPUT_POSTED);
    assert(point.x == input.last_point.x && point.y == input.last_point.y);

    /* A key's cleanup release is posted as it is, with no point. */
    rdx_desktop_input_event key = event_of(RDX_INPUT_KEY, RDX_INPUT_CLEANUP);
    point = mapped;
    assert(appWindowAim(&input, &key, NO, YES, &point) == RDX_INPUT_POSTED);
    assert(point.x == mapped.x && point.y == mapped.y);

    /* With no window shown, a release goes where it maps on the display, as in a desktop session. */
    rdx_app_window_withdraw(&kOwner);
    point = mapped;
    assert(appWindowAim(&input, &release, NO, YES, &point) == RDX_INPUT_POSTED);
    assert(point.x == mapped.x && point.y == mapped.y);
    printf("app window release checks passed\n");
    return 0;
}
