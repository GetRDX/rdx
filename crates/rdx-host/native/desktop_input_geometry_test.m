#import "desktop_input.m"
#include <assert.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdio.h>

/* Measures what apply's per-event permission and geometry checks cost, and what they would
   cost if the display were queried only after a reconfiguration (a gate that is not shipped:
   docs/macos-host.md). Needs no permission and never posts: every apply here returns before
   posting (missing permission or a revision mismatch). Link desktop_capture.m with it. */

enum { ITERATIONS = 10000 };

static rdx_desktop_geometry main_display_geometry(void) {
    CGDirectDisplayID display = CGMainDisplayID();
    CGRect bounds = CGDisplayBounds(display);
    rdx_desktop_geometry geometry = {0};
    geometry.display_id = display;
    geometry.revision = 1;
    geometry.x = bounds.origin.x;
    geometry.y = bounds.origin.y;
    geometry.width = bounds.size.width;
    geometry.height = bounds.size.height;
    geometry.rotation = CGDisplayRotation(display);
    assert(rdx_desktop_display_pixels(display, &geometry.pixel_width, &geometry.pixel_height));
    return geometry;
}

/* An input built the way create builds one, without create's permission check. */
static rdx_desktop_input *unchecked_input(rdx_desktop_geometry geometry) {
    rdx_desktop_input *input = calloc(1, sizeof(*input));
    assert(input);
    input->geometry = geometry;
    input->source = CGEventSourceCreate(kCGEventSourceStatePrivate);
    assert(input->source);
    input->last_point = CGPointMake(geometry.x, geometry.y);
    return input;
}

/* Without permission apply fails before the display is looked at; with it, a revision
   mismatch fails before any post. */
static void apply_checks_permission_before_the_display(void) {
    uint32_t permission = rdx_desktop_input_preflight();
    rdx_desktop_input *input = unchecked_input(main_display_geometry());
    rdx_desktop_input_event move = {0};
    move.kind = RDX_INPUT_MOVE;
    move.display_revision = input->geometry.revision + 1;
    uint32_t expected = permission == RDX_INPUT_POSTED ? RDX_INPUT_DISPLAY_CHANGED : permission;
    assert(rdx_desktop_input_apply(input, &move) == expected);
    if (permission != RDX_INPUT_POSTED) {
        /* A revoked permission fails even a cleanup release, so close reports it uncertain. */
        rdx_desktop_input_event release = {0};
        release.kind = RDX_INPUT_KEY;
        release.code = 0x04;
        release.flags = RDX_INPUT_CLEANUP;
        release.display_revision = input->geometry.revision;
        assert(rdx_desktop_input_apply(input, &release) == permission);
    }
    assert(rdx_desktop_input_release(input) == RDX_INPUT_POSTED);
    printf("{\"permission_first\":true,\"permission\":%u}\n", permission);
}

static double microseconds(uint64_t ticks) {
    static mach_timebase_info_data_t timebase;
    if (!timebase.denom) mach_timebase_info(&timebase);
    return (double)ticks * timebase.numer / timebase.denom / 1000.0;
}

static int compare(const void *left, const void *right) {
    uint64_t a = *(const uint64_t *)left, b = *(const uint64_t *)right;
    return a < b ? -1 : a > b;
}

/* apply's checks after event validation. Ungated is apply today: permission, the revision,
   then the display query. Gated simulates the unshipped gate with no reconfiguration
   pending: permission, the revision, then a clean flag instead of the query. */
static uint64_t time_checks(const rdx_desktop_geometry *geometry, BOOL gated) {
    static _Atomic uint32_t dirty;
    uint64_t revision = geometry->revision;
    uint64_t started = mach_absolute_time();
    uint32_t permission = rdx_desktop_input_preflight();
    BOOL matches = revision == geometry->revision &&
        (gated ? !atomic_exchange(&dirty, 0) : geometryCurrent(geometry));
    uint64_t elapsed = mach_absolute_time() - started;
    assert(permission != RDX_INPUT_WRONG_THREAD && matches);
    return elapsed;
}

static void measure(const char *name, const rdx_desktop_geometry *geometry, BOOL gated) {
    static uint64_t samples[ITERATIONS];
    for (int i = 0; i < ITERATIONS; i++) samples[i] = time_checks(geometry, gated);
    qsort(samples, ITERATIONS, sizeof(samples[0]), compare);
    printf("{\"checks\":\"%s\",\"iterations\":%d,\"p50_us\":%.3f,\"p99_us\":%.3f,\"max_us\":%.3f}\n",
        name, ITERATIONS, microseconds(samples[ITERATIONS / 2]),
        microseconds(samples[ITERATIONS * 99 / 100]), microseconds(samples[ITERATIONS - 1]));
}

int main(void) {
    @autoreleasepool {
        rdx_desktop_geometry geometry = main_display_geometry();
        /* The measurement means nothing unless the display query really runs to the end. */
        assert(geometryCurrent(&geometry));
        apply_checks_permission_before_the_display();
        measure("every_event", &geometry, NO);
        measure("gated_simulated", &geometry, YES);
    }
    return 0;
}
