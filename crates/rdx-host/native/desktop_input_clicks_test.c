#include "desktop_input_clicks.h"
#include <assert.h>
#include <stdio.h>

static const double INTERVAL = 0.5;

static void double_and_triple_clicks_count_up(void) {
    rdx_click_tracker tracker = {0};
    assert(rdx_click_press(&tracker, 0, 10.0, 100, 100, INTERVAL) == 1);
    assert(rdx_click_held(&tracker, 0) == 1);
    assert(rdx_click_press(&tracker, 0, 10.2, 101, 99, INTERVAL) == 2);
    assert(rdx_click_held(&tracker, 0) == 2);
    assert(rdx_click_press(&tracker, 0, 10.4, 100, 100, INTERVAL) == 3);
    assert(rdx_click_held(&tracker, 0) == 3);
}

static void sequence_resets_on_timeout_distance_or_button(void) {
    rdx_click_tracker tracker = {0};
    assert(rdx_click_press(&tracker, 0, 1.0, 50, 50, INTERVAL) == 1);
    assert(rdx_click_press(&tracker, 0, 1.6, 50, 50, INTERVAL) == 1);
    assert(rdx_click_press(&tracker, 0, 1.7, 50 + RDX_CLICK_SLOP_POINTS + 1, 50, INTERVAL) == 1);
    assert(rdx_click_press(&tracker, 0, 1.8, 50 + RDX_CLICK_SLOP_POINTS + 1,
        50 + RDX_CLICK_SLOP_POINTS, INTERVAL) == 2);
    assert(rdx_click_press(&tracker, 1, 1.9, 56, 55, INTERVAL) == 1);
    assert(rdx_click_press(&tracker, 1, 2.0, 56, 55, INTERVAL) == 2);
    assert(rdx_click_press(&tracker, 0, 2.1, 56, 55, INTERVAL) == 1);
}

static void clock_regression_starts_a_new_sequence(void) {
    rdx_click_tracker tracker = {0};
    assert(rdx_click_press(&tracker, 0, 5.0, 0, 0, INTERVAL) == 1);
    assert(rdx_click_press(&tracker, 0, 4.9, 0, 0, INTERVAL) == 1);
}

static void release_keeps_the_count_of_its_own_press(void) {
    rdx_click_tracker tracker = {0};
    assert(rdx_click_held(&tracker, 0) == 1);
    rdx_click_press(&tracker, 0, 1.0, 10, 10, INTERVAL);
    rdx_click_press(&tracker, 0, 1.1, 10, 10, INTERVAL);
    assert(rdx_click_press(&tracker, 1, 1.2, 10, 10, INTERVAL) == 1);
    assert(rdx_click_held(&tracker, 0) == 2);
    assert(rdx_click_held(&tracker, 1) == 1);
}

static void invalid_buttons_are_single_clicks(void) {
    rdx_click_tracker tracker = {0};
    assert(rdx_click_press(&tracker, RDX_CLICK_BUTTONS, 1.0, 0, 0, INTERVAL) == 1);
    assert(rdx_click_press(&tracker, RDX_CLICK_BUTTONS, 1.1, 0, 0, INTERVAL) == 1);
    assert(rdx_click_held(&tracker, RDX_CLICK_BUTTONS) == 1);
    assert(!tracker.has_press);
}

int main(void) {
    double_and_triple_clicks_count_up();
    sequence_resets_on_timeout_distance_or_button();
    clock_regression_starts_a_new_sequence();
    release_keeps_the_count_of_its_own_press();
    invalid_buttons_are_single_clicks();
    puts("click count checks passed");
    return 0;
}
