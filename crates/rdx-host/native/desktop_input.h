#ifndef RDX_DESKTOP_INPUT_H
#define RDX_DESKTOP_INPUT_H
#include "desktop_capture.h"
#ifdef __cplusplus
extern "C" {
#endif

typedef struct rdx_desktop_input rdx_desktop_input;
enum {
    RDX_INPUT_POSTED = 0, RDX_INPUT_INVALID = 1, RDX_INPUT_WRONG_THREAD = 2,
    RDX_INPUT_PERMISSION_MISSING = 3, RDX_INPUT_DISPLAY_CHANGED = 4,
    RDX_INPUT_UNSUPPORTED = 5, RDX_INPUT_FAILED = 6,
    /* Development hosts showing a single-app window (app_window.h): a pointer event that would land outside the
       window, or on another application's window in front of it, is dropped and nothing is posted. */
    RDX_INPUT_OUTSIDE_WINDOW = 7,
};
enum { RDX_INPUT_KEY = 1, RDX_INPUT_MOVE = 2, RDX_INPUT_BUTTON = 3, RDX_INPUT_WHEEL = 4, RDX_INPUT_MOTION = 5 };
enum { RDX_INPUT_DOWN = 1, RDX_INPUT_REPEAT = 2, RDX_INPUT_CLEANUP = 4, RDX_INPUT_HERE = 8, RDX_INPUT_DELTAS = 16 };
enum { RDX_INPUT_LEFT = 0, RDX_INPUT_RIGHT = 1, RDX_INPUT_MIDDLE = 2, RDX_INPUT_BACK = 3, RDX_INPUT_FORWARD = 4 };
enum { RDX_INPUT_MOTION_LIMIT = 16384 };
/* modifiers contains HID E0..E7 bits after this transition. buttons contains held
   button bits. code is a keyboard-page HID usage or one of the button values.
   Coordinates cover the selected display, inclusive 0..65535. Wheel units are pixels,
   limited to +/-4096. Positive values scroll right/down.
   CLEANUP permits only key/button ups and uses the last posted point if geometry changed.
   Caps Lock (0x39) toggles on each down; its up and repeat post nothing.
   MOTION moves the pointer motion_x, motion_y display points from where it last went, each
   within +/-RDX_INPUT_MOTION_LIMIT, as a move or a drag of the buttons held. It is posted at
   that point kept on the display (in a single-app window, in the window's reach), and its
   kCGMouseEventDeltaX and DeltaY carry the whole movement, the part kept off the display too,
   so an application that reads deltas (a game's camera) goes on turning at an edge. It takes
   no DOWN, REPEAT or CLEANUP, and needs the display's geometry as a move does.
   HERE, on a button or a wheel only, lands the event where the pointer last went and ignores
   x and y; a button up may carry it with CLEANUP.
   DELTAS, on a move only, sets the move's delta fields to its point less the last posted point; the first move
   after the input is created or its geometry set has no posted point to measure from and carries (0, 0).
   A move without it carries whatever Core Graphics gives a new event (zero). */
typedef struct {
    uint32_t kind, code, flags, modifiers, buttons;
    uint16_t x, y;
    int32_t wheel_x, wheel_y;
    int32_t motion_x, motion_y;
    uint64_t display_revision;
} rdx_desktop_input_event;

/* All operations require the main thread. No operation requests permission.
   The caller owns pressed state and must post releases before releasing the handle.
   POSTED means Core Graphics accepted submission, not confirmed application delivery. */
uint32_t rdx_desktop_input_preflight(void);
uint32_t rdx_desktop_input_create(const rdx_desktop_geometry *geometry, rdx_desktop_input **input);
/* Development verification only. The caller must retain ownership of this live process. */
uint32_t rdx_desktop_input_create_for_process(const rdx_desktop_geometry *geometry,
    int32_t process_id, int64_t marker, rdx_desktop_input **input);
uint32_t rdx_desktop_input_apply(rdx_desktop_input *input, const rdx_desktop_input_event *event);
uint32_t rdx_desktop_input_release(rdx_desktop_input *input);
/* Points the source at another display (the display-switch design, section 5): events
   carry the new geometry's revision from here on. Only with nothing held: the caller ends
   its lease, which posts every release, first. DISPLAY_CHANGED when the geometry is not the
   display's now, which leaves the source as it was. */
uint32_t rdx_desktop_input_set_geometry(rdx_desktop_input *input, const rdx_desktop_geometry *geometry);

#ifdef __cplusplus
}
#endif
#endif
