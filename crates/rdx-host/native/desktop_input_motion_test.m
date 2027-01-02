#import "desktop_input.m"
#include <assert.h>
#include <stdio.h>

/* Relative motion, events where the pointer last went and the delta fields (desktop_input.h): builds the events apply
   would post and reads their fields. Needs no permission and never posts: events are made and released, and apply is
   asked only of events its validation refuses, which it does before it looks at permission. Link desktop_capture.m
   and what it links (app_window.m) with it. */

/* No display has this number, so no single-app window shows on it unless the test publishes one, and an event that
   got past validation would stop at apply's display check rather than post. */
static const uint32_t kDisplay = 7;
static const char kOwner = 0;
static const double kLastX = 250, kLastY = 200;

static rdx_desktop_input input_on_display(void) {
    rdx_desktop_input input = {0};
    input.geometry.display_id = kDisplay;
    input.geometry.revision = 1;
    input.geometry.width = 1920;
    input.geometry.height = 1080;
    input.source = CGEventSourceCreate(kCGEventSourceStatePrivate);
    assert(input.source);
    input.last_point = CGPointMake(kLastX, kLastY);
    return input;
}

/* An event of `kind` whose x and y map far from where the pointer last went, so an event that lands there shows it
   ignored them. */
static rdx_desktop_input_event event_of(uint32_t kind, uint32_t flags, uint32_t buttons) {
    rdx_desktop_input_event event = {0};
    event.kind = kind;
    event.flags = flags;
    event.buttons = buttons;
    event.x = 65535;
    event.y = 65535;
    event.display_revision = 1;
    return event;
}

static rdx_desktop_input_event motion_of(int32_t dx, int32_t dy, uint32_t buttons) {
    rdx_desktop_input_event motion = event_of(RDX_INPUT_MOTION, 0, buttons);
    motion.motion_x = dx;
    motion.motion_y = dy;
    return motion;
}

/* The event apply would post for `event` on a display with no single-app window: at the point it lands at, made as
   apply makes it. */
static CGEventRef built(rdx_desktop_input *input, const rdx_desktop_input_event *event) {
    CGEventRef native = createEvent(input, event, 0, eventPoint(input, event));
    assert(native);
    return native;
}

static void assert_at(CGEventRef native, double x, double y) {
    CGPoint location = CGEventGetLocation(native);
    assert(location.x == x && location.y == y);
}

/* Both the integer and the double reading of the fields, since an application may read either. */
static void assert_deltas(CGEventRef native, int64_t dx, int64_t dy) {
    assert(CGEventGetIntegerValueField(native, kCGMouseEventDeltaX) == dx);
    assert(CGEventGetIntegerValueField(native, kCGMouseEventDeltaY) == dy);
    assert(CGEventGetDoubleValueField(native, kCGMouseEventDeltaX) == (double)dx);
    assert(CGEventGetDoubleValueField(native, kCGMouseEventDeltaY) == (double)dy);
}

static int64_t button_number(CGEventRef native) {
    return CGEventGetIntegerValueField(native, kCGMouseEventButtonNumber);
}

static void a_motion_moves_from_the_last_point_with_its_movement_as_deltas(void) {
    rdx_desktop_input input = input_on_display();
    rdx_desktop_input_event motion = motion_of(30, -12, 0);
    CGEventRef native = built(&input, &motion);
    assert(CGEventGetType(native) == kCGEventMouseMoved);
    assert_at(native, kLastX + 30, kLastY - 12);
    assert_deltas(native, 30, -12);
    CFRelease(native);
    CFRelease(input.source);
}

static void a_motion_with_a_button_held_drags_that_button(void) {
    const struct { uint32_t buttons; CGEventType type; int64_t number; } cases[] = {
        {1u << RDX_INPUT_LEFT, kCGEventLeftMouseDragged, kCGMouseButtonLeft},
        {1u << RDX_INPUT_RIGHT, kCGEventRightMouseDragged, kCGMouseButtonRight},
        {1u << RDX_INPUT_MIDDLE, kCGEventOtherMouseDragged, kCGMouseButtonCenter},
        {1u << RDX_INPUT_BACK, kCGEventOtherMouseDragged, RDX_INPUT_BACK},
        {1u << RDX_INPUT_FORWARD, kCGEventOtherMouseDragged, RDX_INPUT_FORWARD},
    };
    for (size_t index = 0; index < sizeof(cases) / sizeof(cases[0]); index++) {
        rdx_desktop_input input = input_on_display();
        rdx_desktop_input_event motion = motion_of(-5, 9, cases[index].buttons);
        CGEventRef native = built(&input, &motion);
        assert(CGEventGetType(native) == cases[index].type);
        assert(button_number(native) == cases[index].number);
        assert_at(native, kLastX - 5, kLastY + 9);
        assert_deltas(native, -5, 9);
        CFRelease(native);
        CFRelease(input.source);
    }
}

/* The clamp keeps the cursor on the display, and the delta fields keep the whole movement, so a game's camera goes on
   turning at the edge. */
static void a_motion_past_an_edge_stays_on_the_display_and_keeps_its_whole_movement(void) {
    rdx_desktop_input input = input_on_display();
    rdx_desktop_input_event outward = motion_of(4000, 3000, 0);
    CGEventRef native = built(&input, &outward);
    assert_at(native, nextafter(1920.0, 0.0), nextafter(1080.0, 0.0));
    assert_deltas(native, 4000, 3000);
    CFRelease(native);
    rdx_desktop_input_event back = motion_of(-RDX_INPUT_MOTION_LIMIT, -RDX_INPUT_MOTION_LIMIT, 0);
    native = built(&input, &back);
    assert_at(native, 0, 0);
    assert_deltas(native, -RDX_INPUT_MOTION_LIMIT, -RDX_INPUT_MOTION_LIMIT);
    CFRelease(native);
    CFRelease(input.source);
}

static void buttons_and_the_wheel_marked_here_land_where_the_pointer_last_went(void) {
    rdx_desktop_input input = input_on_display();
    const struct { uint32_t code; uint32_t flags; CGEventType type; } cases[] = {
        {RDX_INPUT_RIGHT, RDX_INPUT_DOWN | RDX_INPUT_HERE, kCGEventRightMouseDown},
        {RDX_INPUT_RIGHT, RDX_INPUT_CLEANUP | RDX_INPUT_HERE, kCGEventRightMouseUp},
        {RDX_INPUT_MIDDLE, RDX_INPUT_DOWN | RDX_INPUT_HERE, kCGEventOtherMouseDown},
        {RDX_INPUT_MIDDLE, RDX_INPUT_CLEANUP | RDX_INPUT_HERE, kCGEventOtherMouseUp},
        {RDX_INPUT_BACK, RDX_INPUT_DOWN | RDX_INPUT_HERE, kCGEventOtherMouseDown},
        {RDX_INPUT_BACK, RDX_INPUT_CLEANUP | RDX_INPUT_HERE, kCGEventOtherMouseUp},
        {RDX_INPUT_FORWARD, RDX_INPUT_DOWN | RDX_INPUT_HERE, kCGEventOtherMouseDown},
        {RDX_INPUT_FORWARD, RDX_INPUT_CLEANUP | RDX_INPUT_HERE, kCGEventOtherMouseUp},
    };
    for (size_t index = 0; index < sizeof(cases) / sizeof(cases[0]); index++) {
        rdx_desktop_input_event button = event_of(RDX_INPUT_BUTTON, cases[index].flags, 0);
        button.code = cases[index].code;
        CGEventRef native = built(&input, &button);
        assert(CGEventGetType(native) == cases[index].type);
        assert(button_number(native) == cases[index].code);
        assert_at(native, kLastX, kLastY);
        CFRelease(native);
    }
    rdx_desktop_input_event wheel = event_of(RDX_INPUT_WHEEL, RDX_INPUT_HERE, 0);
    wheel.wheel_y = 40;
    CGEventRef native = built(&input, &wheel);
    assert(CGEventGetType(native) == kCGEventScrollWheel);
    assert_at(native, kLastX, kLastY);
    CFRelease(native);
    CFRelease(input.source);
}

/* A move without DELTAS is what it was before the flag existed; with it, its fields say how far it went from the
   last point. */
static void a_move_carries_its_distance_as_deltas_only_with_the_flag(void) {
    rdx_desktop_input input = input_on_display();
    input.has_posted_point = YES;
    rdx_desktop_input_event move = event_of(RDX_INPUT_MOVE, 0, 0);
    move.y = 0;
    CGEventRef plain = built(&input, &move);
    int64_t plain_x = CGEventGetIntegerValueField(plain, kCGMouseEventDeltaX);
    int64_t plain_y = CGEventGetIntegerValueField(plain, kCGMouseEventDeltaY);
    assert(plain_x == 0 && plain_y == 0);
    CFRelease(plain);
    move.flags = RDX_INPUT_DELTAS;
    CGEventRef carried = built(&input, &move);
    assert_at(carried, nextafter(1920.0, 0.0), 0);
    assert_deltas(carried, lround(nextafter(1920.0, 0.0) - kLastX), -(int64_t)kLastY);
    CFRelease(carried);
    CFRelease(input.source);
}

/* Before anything is posted, the last point is only where input was bound (the display's origin), so a first DELTAS
   move would report its distance from there as movement: a camera jump. It carries none. Once a point was posted,
   its fields are the distance from that point. */
static void the_first_move_after_binding_carries_no_deltas(void) {
    rdx_desktop_input input = input_on_display();
    rdx_desktop_input_event move = event_of(RDX_INPUT_MOVE, RDX_INPUT_DELTAS, 0);
    CGEventRef first = built(&input, &move);
    assert_at(first, nextafter(1920.0, 0.0), nextafter(1080.0, 0.0));
    assert_deltas(first, 0, 0);
    CFRelease(first);
    input.has_posted_point = YES;
    CGEventRef later = built(&input, &move);
    assert_deltas(later, lround(nextafter(1920.0, 0.0) - kLastX), lround(nextafter(1080.0, 0.0) - kLastY));
    CFRelease(later);
    CFRelease(input.source);
}

/* On a Retina display a pixel is about half a point, so a pointer that moves a pixel at a time lands on fractional
   points. Rounded one move at a time, its deltas would come to a step each (about double the movement across, nothing
   down); they add up to the distance travelled, rounded. */
static void a_run_of_half_point_moves_carries_deltas_that_add_up_to_the_distance(void) {
    rdx_desktop_input input = input_on_display();
    input.has_posted_point = YES;
    rdx_desktop_input_event move = event_of(RDX_INPUT_MOVE, RDX_INPUT_DELTAS, 0);
    move.x = 1000;
    move.y = 1000;
    input.last_point = eventPoint(&input, &move);
    CGPoint start = input.last_point;
    int64_t sum_x = 0, sum_y = 0;
    for (int step = 0; step < 20; step++) {
        /* 18 of 65535 is about 0.53 points across 1920 and 0.30 down 1080. */
        move.x += 18;
        move.y += 18;
        CGEventRef native = built(&input, &move);
        sum_x += CGEventGetIntegerValueField(native, kCGMouseEventDeltaX);
        sum_y += CGEventGetIntegerValueField(native, kCGMouseEventDeltaY);
        CFRelease(native);
        /* Where apply leaves the last point once the move is posted. */
        input.last_point = eventPoint(&input, &move);
    }
    CGPoint end = input.last_point;
    assert(sum_x == lround(end.x) - lround(start.x));
    assert(sum_y == lround(end.y) - lround(start.y));
    assert(fabs((double)sum_x - (end.x - start.x)) < 1.0);
    assert(fabs((double)sum_y - (end.y - start.y)) < 1.0);
    CFRelease(input.source);
}

static void apply_refuses_what_a_kind_does_not_take(void) {
    rdx_desktop_input input = input_on_display();
    rdx_desktop_input_event refused[] = {
        motion_of(RDX_INPUT_MOTION_LIMIT + 1, 0, 0),
        motion_of(0, -RDX_INPUT_MOTION_LIMIT - 1, 0),
        motion_of(INT32_MIN, INT32_MAX, 0),
        event_of(RDX_INPUT_MOTION, RDX_INPUT_DOWN, 0),
        event_of(RDX_INPUT_MOTION, RDX_INPUT_CLEANUP, 0),
        event_of(RDX_INPUT_MOTION, RDX_INPUT_DOWN | RDX_INPUT_REPEAT, 0),
        event_of(RDX_INPUT_KEY, RDX_INPUT_DOWN | RDX_INPUT_HERE, 0),
        event_of(RDX_INPUT_MOVE, RDX_INPUT_HERE, 0),
        event_of(RDX_INPUT_MOTION, RDX_INPUT_HERE, 0),
        event_of(RDX_INPUT_KEY, RDX_INPUT_DOWN | RDX_INPUT_DELTAS, 0),
        event_of(RDX_INPUT_BUTTON, RDX_INPUT_DOWN | RDX_INPUT_DELTAS, 0),
        event_of(RDX_INPUT_WHEEL, RDX_INPUT_DELTAS, 0),
        event_of(RDX_INPUT_MOTION, RDX_INPUT_DELTAS, 0),
    };
    /* Keys that map, so it is the flag that is refused and not the key. */
    refused[6].code = 0x04;
    refused[9].code = 0x04;
    for (size_t index = 0; index < sizeof(refused) / sizeof(refused[0]); index++) {
        assert(rdx_desktop_input_apply(&input, &refused[index]) == RDX_INPUT_INVALID);
    }
    CFRelease(input.source);
}

/* A single-app window (appWindowAim): a motion is aimed as a move is, so one while nothing is in reach is dropped
   rather than posted on the desktop around the window. Where an aimed event lands inside the window depends on the
   live window list, which this test does not have. */
static void a_single_app_window_drops_a_motion_while_nothing_is_in_reach(void) {
    rdx_desktop_input input = input_on_display();
    rdx_app_window_publish(&kOwner, 42, 0, kDisplay, (rdx_app_rect){100, 100, 400, 300});
    rdx_app_window_reach_at(&kOwner, (rdx_app_rect){0, 0, 0, 0});
    rdx_desktop_input_event motion = motion_of(1, 1, 0);
    CGPoint point = eventPoint(&input, &motion);
    assert(appWindowAim(&input, &motion, NO, NO, &point) == RDX_INPUT_OUTSIDE_WINDOW);
    rdx_app_window_withdraw(&kOwner);
    CFRelease(input.source);
}

int main(void) {
    @autoreleasepool {
        a_motion_moves_from_the_last_point_with_its_movement_as_deltas();
        a_motion_with_a_button_held_drags_that_button();
        a_motion_past_an_edge_stays_on_the_display_and_keeps_its_whole_movement();
        buttons_and_the_wheel_marked_here_land_where_the_pointer_last_went();
        a_move_carries_its_distance_as_deltas_only_with_the_flag();
        the_first_move_after_binding_carries_no_deltas();
        a_run_of_half_point_moves_carries_deltas_that_add_up_to_the_distance();
        apply_refuses_what_a_kind_does_not_take();
        a_single_app_window_drops_a_motion_while_nothing_is_in_reach();
    }
    printf("desktop input motion checks passed\n");
    return 0;
}
