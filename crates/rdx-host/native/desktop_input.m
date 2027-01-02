#import "desktop_input.h"
#include "desktop_input_clicks.h"
#import "app_window.h"
#import "viewing_notice.h"
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#include <math.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <time.h>

enum {
    RDX_INPUT_MODIFIERS_CONTROL = (1u << 0) | (1u << 4),
    RDX_INPUT_MODIFIERS_SHIFT = (1u << 1) | (1u << 5),
    RDX_INPUT_MODIFIERS_ALT = (1u << 2) | (1u << 6),
    RDX_INPUT_MODIFIERS_COMMAND = (1u << 3) | (1u << 7),
};

static const uint64_t RDX_INPUT_CACHE_TTL_NS = 1000000000ull; /* 1 s */

static _Atomic uint64_t rdxDisplayReconfigGen = 0;

static void rdxDisplayReconfigCallback(CGDirectDisplayID display, CGDisplayChangeSummaryFlags flags,
    void *userInfo) {
    (void)display;
    (void)flags;
    (void)userInfo;
    atomic_fetch_add_explicit(&rdxDisplayReconfigGen, 1, memory_order_release);
}

static BOOL ensureDisplayReconfigCallback(void) {
    static dispatch_once_t once;
    static BOOL registered = NO;
    dispatch_once(&once, ^{
        registered = CGDisplayRegisterReconfigurationCallback(rdxDisplayReconfigCallback, NULL) == kCGErrorSuccess;
    });
    return registered;
}

struct rdx_desktop_input {
    rdx_desktop_geometry geometry;
    CGEventSourceRef source;
    CGPoint last_point;
    BOOL has_posted_point;
    rdx_click_tracker clicks;
    pid_t process_id;
    int64_t marker;
    BOOL caps_locked;
    BOOL preflight_ok;
    uint64_t preflight_checked_ns;
    BOOL geometry_verified;
    uint64_t geometry_reconfig_gen;
    uint64_t geometry_checked_ns;
};

static BOOL geometryValid(const rdx_desktop_geometry *geometry) {
    return geometry && geometry->display_id && geometry->revision &&
        geometry->pixel_width && geometry->pixel_height &&
        isfinite(geometry->x) && isfinite(geometry->y) &&
        isfinite(geometry->width) && isfinite(geometry->height) &&
        isfinite(geometry->rotation) && geometry->width > 0 && geometry->height > 0 &&
        isfinite(geometry->x + geometry->width) && isfinite(geometry->y + geometry->height);
}

static BOOL geometryCurrent(const rdx_desktop_geometry *geometry) {
    CGRect expected = CGRectMake(geometry->x, geometry->y, geometry->width, geometry->height);
    uint32_t width = 0, height = 0;
    return CGDisplayIsOnline(geometry->display_id) &&
        CGRectEqualToRect(CGDisplayBounds(geometry->display_id), expected) &&
        rdx_desktop_display_pixels(geometry->display_id, &width, &height) &&
        width == geometry->pixel_width && height == geometry->pixel_height &&
        CGDisplayRotation(geometry->display_id) == geometry->rotation;
}

static BOOL isKeyOrButtonEvent(uint32_t kind) {
    return kind == RDX_INPUT_KEY || kind == RDX_INPUT_BUTTON;
}

static CGPoint mappedPoint(const rdx_desktop_input *input, const rdx_desktop_input_event *event) {
    rdx_desktop_geometry geometry = input->geometry;
    CGPoint point = input->last_point;
    /* A single-app window: the picture is the part of the window capture shows now (app_window.h). */
    rdx_app_window_mapping mapping;
    if (rdx_app_window_target(geometry.display_id, &mapping)) {
        if (!rdx_app_window_point(mapping.shown, event->x, event->y, &point.x, &point.y)) point = input->last_point;
        return point;
    }
    point.x = MIN(geometry.x + (double)event->x / UINT16_MAX * geometry.width,
        nextafter(geometry.x + geometry.width, geometry.x));
    point.y = MIN(geometry.y + (double)event->y / UINT16_MAX * geometry.height,
        nextafter(geometry.y + geometry.height, geometry.y));
    return point;
}

/* value kept between origin and the last point before origin + length, as mappedPoint keeps a point on the display. */
static double keptWithin(double value, double origin, double length) {
    return fmin(fmax(value, origin), nextafter(origin + length, origin));
}

/* Where a MOTION goes: the last point moved by its movement, kept within area. */
static CGPoint motionPoint(CGPoint last, const rdx_desktop_input_event *event, rdx_app_rect area) {
    return CGPointMake(keptWithin(last.x + event->motion_x, area.x, area.width),
        keptWithin(last.y + event->motion_y, area.y, area.height));
}

/* Where a pointer event lands on the display, before a single-app window aims it (appWindowAim): an event marked HERE
   where the pointer last went, a MOTION that point moved and kept on the display, any other at its point. */
static CGPoint eventPoint(const rdx_desktop_input *input, const rdx_desktop_input_event *event) {
    if (event->flags & RDX_INPUT_HERE) return input->last_point;
    if (event->kind == RDX_INPUT_MOTION) {
        rdx_desktop_geometry geometry = input->geometry;
        return motionPoint(input->last_point, event,
            (rdx_app_rect){geometry.x, geometry.y, geometry.width, geometry.height});
    }
    return mappedPoint(input, event);
}

static CGEventType moveType(uint32_t buttons) {
    if (buttons & (1u << RDX_INPUT_LEFT)) return kCGEventLeftMouseDragged;
    if (buttons & (1u << RDX_INPUT_RIGHT)) return kCGEventRightMouseDragged;
    if (buttons & ((1u << RDX_INPUT_MIDDLE) | (1u << RDX_INPUT_BACK) | (1u << RDX_INPUT_FORWARD)))
        return kCGEventOtherMouseDragged;
    return kCGEventMouseMoved;
}

static CGMouseButton moveButton(uint32_t buttons) {
    if (buttons & (1u << RDX_INPUT_LEFT)) return kCGMouseButtonLeft;
    if (buttons & (1u << RDX_INPUT_RIGHT)) return kCGMouseButtonRight;
    if (buttons & (1u << RDX_INPUT_MIDDLE)) return kCGMouseButtonCenter;
    if (buttons & (1u << RDX_INPUT_BACK)) return (CGMouseButton)RDX_INPUT_BACK;
    if (buttons & (1u << RDX_INPUT_FORWARD)) return (CGMouseButton)RDX_INPUT_FORWARD;
    return kCGMouseButtonLeft;
}

/* The point a pointer event aims at in a single-app window, in *x and *y, and whether it lies in the window's reach:
   for an event marked HERE where the pointer last went, for a MOTION that point moved and kept in the reach, for any
   other its point on the part of the window the picture shows. *x and *y are left as they were when that point cannot
   be mapped. */
static BOOL appWindowPoint(const rdx_desktop_input *input, const rdx_desktop_input_event *event,
    const rdx_app_window_mapping *mapping, double *x, double *y) {
    CGPoint point = input->last_point;
    if (event->kind == RDX_INPUT_MOTION) {
        point = motionPoint(input->last_point, event, mapping->reach);
    } else if (!(event->flags & RDX_INPUT_HERE) &&
        !rdx_app_window_point(mapping->shown, event->x, event->y, &point.x, &point.y)) {
        return NO;
    }
    *x = point.x;
    *y = point.y;
    return rdx_app_rect_contains(mapping->reach, point.x, point.y);
}

/* A single-app window (app_window.h). A key brings the application to the front first. A move, a wheel or a press
   lands only inside the window as the window list gives it now, within the display's usable area, and only where no
   other application's window is in front of it, else it is dropped with RDX_INPUT_OUTSIDE_WINDOW; a press brings the
   application to the front even then, so a covered window takes the next one. A release is never dropped: one that
   would land outside the window or on another application's window is posted where the pointer last went, so a
   drag that ends over another application lets go in the window rather than dropping into that application. Every
   button release is a cleanup (src/desktop_input.rs), so this holds for cleanups too; a key's cleanup is posted as it
   is. A MOTION is kept in the window's reach and then checked as a move, so one while nothing is in reach is dropped.
   An event marked HERE is aimed where the pointer last went, so a release so marked is always posted there. */
static uint32_t appWindowAim(const rdx_desktop_input *input, const rdx_desktop_input_event *event, BOOL down,
    BOOL cleanup, CGPoint *point) {
    rdx_app_window_mapping mapping;
    if (!rdx_app_window_target(input->geometry.display_id, &mapping)) return RDX_INPUT_POSTED;
    BOOL isRelease = event->kind == RDX_INPUT_BUTTON && !down;
    if (cleanup && !isRelease) return RDX_INPUT_POSTED;
    if (event->kind == RDX_INPUT_KEY) {
        rdx_app_window_front(mapping.process_id);
        return RDX_INPUT_POSTED;
    }
    rdx_desktop_geometry geometry = input->geometry;
    rdx_app_rect display = {geometry.x, geometry.y, geometry.width, geometry.height};
    double x = 0, y = 0;
    BOOL isInside = appWindowPoint(input, event, &mapping, &x, &y);
    if (isRelease) {
        BOOL isOwn = isInside &&
            rdx_app_window_uncovered(mapping.window, mapping.process_id, CGPointMake(x, y), display);
        *point = isOwn ? CGPointMake(x, y) : input->last_point;
        return RDX_INPUT_POSTED;
    }
    if (!isInside) return RDX_INPUT_OUTSIDE_WINDOW;
    if (event->kind == RDX_INPUT_BUTTON) rdx_app_window_front(mapping.process_id);
    if (!rdx_app_window_uncovered(mapping.window, mapping.process_id, CGPointMake(x, y), display))
        return RDX_INPUT_OUTSIDE_WINDOW;
    *point = CGPointMake(x, y);
    return RDX_INPUT_POSTED;
}

static int64_t clickState(rdx_desktop_input *input, uint32_t button, BOOL down, CGPoint point) {
    if (!down) return rdx_click_held(&input->clicks, button);
    return rdx_click_press(&input->clicks, button, NSProcessInfo.processInfo.systemUptime,
        point.x, point.y, NSEvent.doubleClickInterval);
}

static BOOL keyCode(uint32_t usage, CGKeyCode *code) {
    static const CGKeyCode letters[] = {
        kVK_ANSI_A, kVK_ANSI_B, kVK_ANSI_C, kVK_ANSI_D, kVK_ANSI_E, kVK_ANSI_F,
        kVK_ANSI_G, kVK_ANSI_H, kVK_ANSI_I, kVK_ANSI_J, kVK_ANSI_K, kVK_ANSI_L,
        kVK_ANSI_M, kVK_ANSI_N, kVK_ANSI_O, kVK_ANSI_P, kVK_ANSI_Q, kVK_ANSI_R,
        kVK_ANSI_S, kVK_ANSI_T, kVK_ANSI_U, kVK_ANSI_V, kVK_ANSI_W, kVK_ANSI_X,
        kVK_ANSI_Y, kVK_ANSI_Z,
    };
    static const CGKeyCode digits[] = {
        kVK_ANSI_1, kVK_ANSI_2, kVK_ANSI_3, kVK_ANSI_4, kVK_ANSI_5,
        kVK_ANSI_6, kVK_ANSI_7, kVK_ANSI_8, kVK_ANSI_9, kVK_ANSI_0,
    };
    static const CGKeyCode functions[] = {
        kVK_F1, kVK_F2, kVK_F3, kVK_F4, kVK_F5, kVK_F6,
        kVK_F7, kVK_F8, kVK_F9, kVK_F10, kVK_F11, kVK_F12,
    };
    static const CGKeyCode modifiers[] = {
        kVK_Control, kVK_Shift, kVK_Option, kVK_Command,
        kVK_RightControl, kVK_RightShift, kVK_RightOption, kVK_RightCommand,
    };
    if (usage >= 0x04 && usage <= 0x1d) { *code = letters[usage - 0x04]; return YES; }
    if (usage >= 0x1e && usage <= 0x27) { *code = digits[usage - 0x1e]; return YES; }
    if (usage >= 0x3a && usage <= 0x45) { *code = functions[usage - 0x3a]; return YES; }
    if (usage >= 0xe0 && usage <= 0xe7) { *code = modifiers[usage - 0xe0]; return YES; }
    switch (usage) {
        case 0x28: *code = kVK_Return; return YES;
        case 0x29: *code = kVK_Escape; return YES;
        case 0x2a: *code = kVK_Delete; return YES;
        case 0x2b: *code = kVK_Tab; return YES;
        case 0x2c: *code = kVK_Space; return YES;
        case 0x2d: *code = kVK_ANSI_Minus; return YES;
        case 0x2e: *code = kVK_ANSI_Equal; return YES;
        case 0x2f: *code = kVK_ANSI_LeftBracket; return YES;
        case 0x30: *code = kVK_ANSI_RightBracket; return YES;
        case 0x31: *code = kVK_ANSI_Backslash; return YES;
        case 0x33: *code = kVK_ANSI_Semicolon; return YES;
        case 0x34: *code = kVK_ANSI_Quote; return YES;
        case 0x35: *code = kVK_ANSI_Grave; return YES;
        case 0x36: *code = kVK_ANSI_Comma; return YES;
        case 0x37: *code = kVK_ANSI_Period; return YES;
        case 0x38: *code = kVK_ANSI_Slash; return YES;
        case 0x39: *code = kVK_CapsLock; return YES;
        case 0x49: *code = kVK_Help; return YES;
        case 0x4a: *code = kVK_Home; return YES;
        case 0x4b: *code = kVK_PageUp; return YES;
        case 0x4c: *code = kVK_ForwardDelete; return YES;
        case 0x4d: *code = kVK_End; return YES;
        case 0x4e: *code = kVK_PageDown; return YES;
        case 0x4f: *code = kVK_RightArrow; return YES;
        case 0x50: *code = kVK_LeftArrow; return YES;
        case 0x51: *code = kVK_DownArrow; return YES;
        case 0x52: *code = kVK_UpArrow; return YES;
        case 0x53: *code = kVK_ANSI_KeypadClear; return YES;
        case 0x54: *code = kVK_ANSI_KeypadDivide; return YES;
        case 0x55: *code = kVK_ANSI_KeypadMultiply; return YES;
        case 0x56: *code = kVK_ANSI_KeypadMinus; return YES;
        case 0x57: *code = kVK_ANSI_KeypadPlus; return YES;
        case 0x58: *code = kVK_ANSI_KeypadEnter; return YES;
        case 0x59: *code = kVK_ANSI_Keypad1; return YES;
        case 0x5a: *code = kVK_ANSI_Keypad2; return YES;
        case 0x5b: *code = kVK_ANSI_Keypad3; return YES;
        case 0x5c: *code = kVK_ANSI_Keypad4; return YES;
        case 0x5d: *code = kVK_ANSI_Keypad5; return YES;
        case 0x5e: *code = kVK_ANSI_Keypad6; return YES;
        case 0x5f: *code = kVK_ANSI_Keypad7; return YES;
        case 0x60: *code = kVK_ANSI_Keypad8; return YES;
        case 0x61: *code = kVK_ANSI_Keypad9; return YES;
        case 0x62: *code = kVK_ANSI_Keypad0; return YES;
        case 0x63: *code = kVK_ANSI_KeypadDecimal; return YES;
        case 0x64: *code = kVK_ISO_Section; return YES;
        case 0x67: *code = kVK_ANSI_KeypadEquals; return YES;
        case 0x68: *code = kVK_F13; return YES;
        case 0x69: *code = kVK_F14; return YES;
        case 0x6a: *code = kVK_F15; return YES;
        case 0x6b: *code = kVK_F16; return YES;
        case 0x6c: *code = kVK_F17; return YES;
        case 0x6d: *code = kVK_F18; return YES;
        case 0x6e: *code = kVK_F19; return YES;
        case 0x6f: *code = kVK_F20; return YES;
        default: return NO;
    }
}

static CGEventFlags eventFlags(uint32_t modifiers, BOOL caps_locked) {
    CGEventFlags flags = caps_locked ? kCGEventFlagMaskAlphaShift : 0;
    if (modifiers & RDX_INPUT_MODIFIERS_CONTROL) flags |= kCGEventFlagMaskControl;
    if (modifiers & RDX_INPUT_MODIFIERS_SHIFT) flags |= kCGEventFlagMaskShift;
    if (modifiers & RDX_INPUT_MODIFIERS_ALT) flags |= kCGEventFlagMaskAlternate;
    if (modifiers & RDX_INPUT_MODIFIERS_COMMAND) flags |= kCGEventFlagMaskCommand;
    return flags;
}

uint32_t rdx_desktop_input_preflight(void) {
    if (!NSThread.isMainThread) return RDX_INPUT_WRONG_THREAD;
    return AXIsProcessTrusted() && CGPreflightPostEventAccess()
        ? RDX_INPUT_POSTED : RDX_INPUT_PERMISSION_MISSING;
}

static uint32_t preflightCached(rdx_desktop_input *input, uint64_t now_ns) {
    if (input->preflight_ok && now_ns - input->preflight_checked_ns < RDX_INPUT_CACHE_TTL_NS)
        return RDX_INPUT_POSTED;
    uint32_t permission = rdx_desktop_input_preflight();
    input->preflight_ok = (permission == RDX_INPUT_POSTED);
    input->preflight_checked_ns = now_ns;
    return permission;
}

static BOOL geometryCurrentCached(rdx_desktop_input *input, uint64_t now_ns) {
    if (ensureDisplayReconfigCallback()) {
        uint64_t gen = atomic_load_explicit(&rdxDisplayReconfigGen, memory_order_acquire);
        if (input->geometry_verified && input->geometry_reconfig_gen == gen &&
            now_ns - input->geometry_checked_ns < RDX_INPUT_CACHE_TTL_NS)
            return YES;
        BOOL current = geometryCurrent(&input->geometry);
        input->geometry_verified = current;
        input->geometry_reconfig_gen = gen;
        input->geometry_checked_ns = now_ns;
        return current;
    }
    return geometryCurrent(&input->geometry);
}

static uint32_t createInput(const rdx_desktop_geometry *geometry, pid_t process_id,
    int64_t marker, rdx_desktop_input **input) {
    if (!NSThread.isMainThread) return RDX_INPUT_WRONG_THREAD;
    if (!input || *input || !geometryValid(geometry)) return RDX_INPUT_INVALID;
    uint64_t now_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    uint32_t permission = rdx_desktop_input_preflight();
    if (permission != RDX_INPUT_POSTED) return permission;
    BOOL hasReconfig = ensureDisplayReconfigCallback();
    uint64_t gen = atomic_load_explicit(&rdxDisplayReconfigGen, memory_order_acquire);
    if (!geometryCurrent(geometry)) return RDX_INPUT_DISPLAY_CHANGED;
    CGEventSourceRef source = CGEventSourceCreate(kCGEventSourceStatePrivate);
    if (!source) return RDX_INPUT_FAILED;
    rdx_desktop_input *created = calloc(1, sizeof(*created));
    if (!created) { CFRelease(source); return RDX_INPUT_FAILED; }
    created->geometry = *geometry;
    created->source = source;
    created->last_point = CGPointMake(geometry->x, geometry->y);
    created->process_id = process_id;
    created->marker = marker;
    created->caps_locked = (CGEventSourceFlagsState(kCGEventSourceStateCombinedSessionState) &
        kCGEventFlagMaskAlphaShift) != 0;
    created->preflight_ok = YES;
    created->preflight_checked_ns = now_ns;
    created->geometry_verified = hasReconfig;
    created->geometry_reconfig_gen = gen;
    created->geometry_checked_ns = now_ns;
    *input = created;
    return RDX_INPUT_POSTED;
}

uint32_t rdx_desktop_input_create(const rdx_desktop_geometry *geometry, rdx_desktop_input **input) {
    return createInput(geometry, 0, 0, input);
}

uint32_t rdx_desktop_input_create_for_process(const rdx_desktop_geometry *geometry,
    int32_t process_id, int64_t marker, rdx_desktop_input **input) {
    if (process_id <= 0 || marker == 0) return RDX_INPUT_INVALID;
    return createInput(geometry, process_id, marker, input);
}

/* Whether apply can post event at all, before it looks at permission or the display: INVALID for a value or flag its
   kind does not take, UNSUPPORTED for a key or button this host cannot post. A key's code goes to *key. */
static uint32_t validated(const rdx_desktop_input *input, const rdx_desktop_input_event *event, CGKeyCode *key) {
    if (!input || !event || (event->modifiers & ~0xffu) || (event->buttons & ~0x1fu) ||
        (event->flags & ~(RDX_INPUT_DOWN | RDX_INPUT_REPEAT | RDX_INPUT_CLEANUP | RDX_INPUT_HERE | RDX_INPUT_DELTAS)))
        return RDX_INPUT_INVALID;
    uint32_t kind = event->kind;
    BOOL down = (event->flags & RDX_INPUT_DOWN) != 0;
    BOOL repeat = (event->flags & RDX_INPUT_REPEAT) != 0;
    BOOL cleanup = (event->flags & RDX_INPUT_CLEANUP) != 0;
    if (cleanup && (down || repeat || !isKeyOrButtonEvent(kind))) return RDX_INPUT_INVALID;
    if (repeat && (kind != RDX_INPUT_KEY || !down)) return RDX_INPUT_INVALID;
    if (down && !isKeyOrButtonEvent(kind)) return RDX_INPUT_INVALID;
    if ((event->flags & RDX_INPUT_HERE) && kind != RDX_INPUT_BUTTON && kind != RDX_INPUT_WHEEL) return RDX_INPUT_INVALID;
    if ((event->flags & RDX_INPUT_DELTAS) && kind != RDX_INPUT_MOVE) return RDX_INPUT_INVALID;
    switch (kind) {
        case RDX_INPUT_KEY: return keyCode(event->code, key) ? RDX_INPUT_POSTED : RDX_INPUT_UNSUPPORTED;
        case RDX_INPUT_BUTTON: return event->code > RDX_INPUT_FORWARD ? RDX_INPUT_UNSUPPORTED : RDX_INPUT_POSTED;
        case RDX_INPUT_MOVE: return RDX_INPUT_POSTED;
        case RDX_INPUT_WHEEL:
            return event->wheel_x < -4096 || event->wheel_x > 4096 ||
                event->wheel_y < -4096 || event->wheel_y > 4096 ? RDX_INPUT_INVALID : RDX_INPUT_POSTED;
        case RDX_INPUT_MOTION:
            return event->motion_x < -RDX_INPUT_MOTION_LIMIT || event->motion_x > RDX_INPUT_MOTION_LIMIT ||
                event->motion_y < -RDX_INPUT_MOTION_LIMIT || event->motion_y > RDX_INPUT_MOTION_LIMIT
                ? RDX_INPUT_INVALID : RDX_INPUT_POSTED;
        default: return RDX_INPUT_INVALID;
    }
}

/* Caps Lock is a lock, not a held key: a press toggles it through a flags-changed event, and a release or repeat
   changes nothing, so apply posts nothing for them. */
static BOOL isUnchangedCapsLock(const rdx_desktop_input_event *event, CGKeyCode key) {
    return event->kind == RDX_INPUT_KEY && key == kVK_CapsLock &&
        (!(event->flags & RDX_INPUT_DOWN) || (event->flags & RDX_INPUT_REPEAT));
}

static CGEventRef keyEvent(rdx_desktop_input *input, const rdx_desktop_input_event *event, CGKeyCode key) {
    BOOL down = (event->flags & RDX_INPUT_DOWN) != 0;
    if (key == kVK_CapsLock) {
        CGEventRef native = CGEventCreateKeyboardEvent(input->source, key, true);
        if (native) {
            CGEventSetType(native, kCGEventFlagsChanged);
            input->caps_locked = !input->caps_locked;
        }
        return native;
    }
    CGEventRef native = CGEventCreateKeyboardEvent(input->source, key, down);
    if (native) CGEventSetIntegerValueField(native, kCGKeyboardEventAutorepeat, (event->flags & RDX_INPUT_REPEAT) != 0);
    return native;
}

/* A move, or a drag of the buttons held, to point: what a MOVE and a MOTION post. */
static CGEventRef pointerMove(rdx_desktop_input *input, const rdx_desktop_input_event *event, CGPoint point) {
    CGMouseButton button = moveButton(event->buttons);
    CGEventRef native = CGEventCreateMouseEvent(input->source, moveType(event->buttons), point, button);
    if (native && event->buttons) {
        CGEventSetIntegerValueField(native, kCGMouseEventButtonNumber, (int64_t)button);
        CGEventSetIntegerValueField(native, kCGMouseEventClickState, rdx_click_held(&input->clicks, (uint32_t)button));
    }
    return native;
}

/* The integer fields alone: Core Graphics keeps them as integers and gives the double reading the same value. */
static void setDeltas(CGEventRef native, int64_t dx, int64_t dy) {
    CGEventSetIntegerValueField(native, kCGMouseEventDeltaX, dx);
    CGEventSetIntegerValueField(native, kCGMouseEventDeltaY, dy);
}

static CGEventRef buttonEvent(rdx_desktop_input *input, const rdx_desktop_input_event *event, CGPoint point) {
    static const CGEventType downs[] = {
        kCGEventLeftMouseDown, kCGEventRightMouseDown, kCGEventOtherMouseDown,
        kCGEventOtherMouseDown, kCGEventOtherMouseDown
    };
    static const CGEventType ups[] = {
        kCGEventLeftMouseUp, kCGEventRightMouseUp, kCGEventOtherMouseUp,
        kCGEventOtherMouseUp, kCGEventOtherMouseUp
    };
    BOOL down = (event->flags & RDX_INPUT_DOWN) != 0;
    CGEventRef native = CGEventCreateMouseEvent(input->source, down ? downs[event->code] : ups[event->code],
        point, (CGMouseButton)event->code);
    if (native) {
        CGEventSetIntegerValueField(native, kCGMouseEventButtonNumber, (int64_t)event->code);
        CGEventSetIntegerValueField(native, kCGMouseEventClickState,
            clickState(input, event->code, down, point));
    }
    return native;
}

/* The event apply posts for a validated event at point, with its modifiers and marker, or NULL when Core Graphics
   made none. A press counts in its button's click sequence and a Caps Lock press toggles the lock, so it is made only
   to be posted. The last point is still the one before this event. */
static CGEventRef createEvent(rdx_desktop_input *input, const rdx_desktop_input_event *event, CGKeyCode key,
    CGPoint point) {
    CGEventRef native = NULL;
    switch (event->kind) {
        case RDX_INPUT_KEY: native = keyEvent(input, event, key); break;
        case RDX_INPUT_MOVE:
            native = pointerMove(input, event, point);
            /* Before a point is posted, last_point is only where input was bound, not where the pointer was. Each
               point is rounded, not each difference, so a run of moves of a fraction of a point (a pixel on a Retina
               display) carries deltas that add up to the rounded distance travelled. */
            if (native && (event->flags & RDX_INPUT_DELTAS) && input->has_posted_point)
                setDeltas(native, lround(point.x) - lround(input->last_point.x),
                    lround(point.y) - lround(input->last_point.y));
            else if (native && (event->flags & RDX_INPUT_DELTAS)) setDeltas(native, 0, 0);
            break;
        case RDX_INPUT_MOTION:
            native = pointerMove(input, event, point);
            if (native) setDeltas(native, event->motion_x, event->motion_y);
            break;
        case RDX_INPUT_BUTTON: native = buttonEvent(input, event, point); break;
        case RDX_INPUT_WHEEL:
            native = CGEventCreateScrollWheelEvent(input->source, kCGScrollEventUnitPixel, 2,
                -event->wheel_y, -event->wheel_x);
            if (native) CGEventSetLocation(native, point);
            break;
    }
    if (!native) return NULL;
    CGEventSetFlags(native, eventFlags(event->modifiers, input->caps_locked));
    CGEventSetIntegerValueField(native, kCGEventSourceUserData, input->marker);
    return native;
}

uint32_t rdx_desktop_input_apply(rdx_desktop_input *input, const rdx_desktop_input_event *event) {
    if (!NSThread.isMainThread) return RDX_INPUT_WRONG_THREAD;
    CGKeyCode key = 0;
    uint32_t valid = validated(input, event, &key);
    if (valid != RDX_INPUT_POSTED) return valid;
    uint64_t now_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    uint32_t permission = preflightCached(input, now_ns);
    if (permission != RDX_INPUT_POSTED) return permission;
    uint32_t kind = event->kind;
    BOOL down = (event->flags & RDX_INPUT_DOWN) != 0;
    BOOL cleanup = (event->flags & RDX_INPUT_CLEANUP) != 0;
    BOOL geometryMatches = event->display_revision == input->geometry.revision &&
        geometryCurrentCached(input, now_ns);
    if (!cleanup && !geometryMatches) return RDX_INPUT_DISPLAY_CHANGED;
    CGPoint point = input->last_point;
    if (geometryMatches && kind != RDX_INPUT_KEY) point = eventPoint(input, event);
    if (geometryMatches) {
        uint32_t aimed = appWindowAim(input, event, down, cleanup, &point);
        if (aimed != RDX_INPUT_POSTED) return aimed;
    }
    if (isUnchangedCapsLock(event, key)) return RDX_INPUT_POSTED;
    CGEventRef native = createEvent(input, event, key, point);
    if (!native) return RDX_INPUT_FAILED;
    if (input->process_id) {
        CGEventPostToPid(input->process_id, native);
    } else {
        /* The viewer's pointer goes through the viewing notice, which it does not see. */
        if (kind != RDX_INPUT_KEY) rdx_viewing_notice_remote_pointer();
        CGEventPost(kCGHIDEventTap, native);
    }
    CFRelease(native);
    if (kind != RDX_INPUT_KEY) {
        input->last_point = point;
        input->has_posted_point = YES;
    }
    return RDX_INPUT_POSTED;
}

uint32_t rdx_desktop_input_set_geometry(rdx_desktop_input *input, const rdx_desktop_geometry *geometry) {
    if (!NSThread.isMainThread) return RDX_INPUT_WRONG_THREAD;
    if (!input || !geometryValid(geometry)) return RDX_INPUT_INVALID;
    BOOL hasReconfig = ensureDisplayReconfigCallback();
    uint64_t gen = atomic_load_explicit(&rdxDisplayReconfigGen, memory_order_acquire);
    uint64_t now_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    if (!geometryCurrent(geometry)) return RDX_INPUT_DISPLAY_CHANGED;
    input->geometry = *geometry;
    input->last_point = CGPointMake(geometry->x, geometry->y);
    input->has_posted_point = NO;
    input->clicks = (rdx_click_tracker){0};
    input->geometry_verified = hasReconfig;
    input->geometry_reconfig_gen = gen;
    input->geometry_checked_ns = now_ns;
    return RDX_INPUT_POSTED;
}

uint32_t rdx_desktop_input_release(rdx_desktop_input *input) {
    if (!NSThread.isMainThread) return RDX_INPUT_WRONG_THREAD;
    if (!input) return RDX_INPUT_INVALID;
    CFRelease(input->source);
    free(input);
    return RDX_INPUT_POSTED;
}
