#ifndef RDX_DESKTOP_INPUT_CLICKS_H
#define RDX_DESKTOP_INPUT_CLICKS_H
#include <stdbool.h>
#include <stdint.h>

enum { RDX_CLICK_BUTTONS = 3 };
/* Screen-point radius a repeated press may drift and still extend the click sequence. */
#define RDX_CLICK_SLOP_POINTS 5.0

/* Tracks multi-click sequences the way a physical mouse does, so posted events carry
   the click state AppKit uses to recognize double and triple clicks. Zero-initialize. */
typedef struct {
    bool has_press;
    uint32_t last_button;
    double last_time, last_x, last_y;
    uint32_t last_count;
    uint32_t pressed_count[RDX_CLICK_BUTTONS];
} rdx_click_tracker;

/* Returns the click state for a button press at time seconds (monotonic) and point x,y.
   A press extends the previous sequence only for the same button, within interval
   seconds, and within RDX_CLICK_SLOP_POINTS on each axis. */
static inline uint32_t rdx_click_press(rdx_click_tracker *tracker, uint32_t button,
    double time, double x, double y, double interval) {
    if (button >= RDX_CLICK_BUTTONS) return 1;
    double elapsed = time - tracker->last_time;
    double dx = x - tracker->last_x, dy = y - tracker->last_y;
    bool continues = tracker->has_press && tracker->last_button == button &&
        elapsed >= 0 && elapsed <= interval &&
        dx >= -RDX_CLICK_SLOP_POINTS && dx <= RDX_CLICK_SLOP_POINTS &&
        dy >= -RDX_CLICK_SLOP_POINTS && dy <= RDX_CLICK_SLOP_POINTS;
    uint32_t count = continues && tracker->last_count < UINT32_MAX ? tracker->last_count + 1 : 1;
    tracker->has_press = true;
    tracker->last_button = button;
    tracker->last_time = time;
    tracker->last_x = x;
    tracker->last_y = y;
    tracker->last_count = count;
    tracker->pressed_count[button] = count;
    return count;
}

/* Click state for a release or drag of button: the count assigned at its press. */
static inline uint32_t rdx_click_held(const rdx_click_tracker *tracker, uint32_t button) {
    if (button >= RDX_CLICK_BUTTONS || tracker->pressed_count[button] == 0) return 1;
    return tracker->pressed_count[button];
}
#endif
