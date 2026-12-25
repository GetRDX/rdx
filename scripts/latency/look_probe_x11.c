// Development-only look probe for the pointer-lock programme (docs/superpowers/specs/2026-11-15-guest-pointer-lock-scope.md,
// section 3.2), Linux X11 counterpart of look_probe.m and look_probe_win.cpp: the same flags and the same JSON lines.
// A stand-in for a game: it reads the mouse the way games do and draws a camera, so a driver can check that known
// relative-movement sums reached an app unchanged. Never shipped.
//
// A window the size of the root window, mapped and raised (no window manager is needed, so it works on a bare Xvfb),
// shows a ring of 36 numbered stripes (stripe i covers yaw 10*i to 10*i+10 degrees; a screen width shows 90 degrees),
// offset by yaw = k * sum(dx) and pitch = k * sum(dy) over every gesture of the run, with the sums as numbers in the
// middle (drawn with filled rectangles, since core X fonts are tiny). A gesture runs from a right press on the window to
// its release. On the press the pointer is grabbed, confined to the window and hidden; during the grab the probe sums
// XInput 2 raw motion (the unaccelerated valuators 0 and 1 are the primary reading, the accelerated ones are logged
// beside them). On release it ungrabs and warps the pointer back to the press point.
//
// XInput 2 raw events arrive on the root window whatever window the pointer is over, so they are summed only while a
// gesture's grab is active. Raw events selected for XIAllDevices come twice, once for the master and once for the slave
// that made the motion: only the slave's copy is counted (its deviceid is a slave), and its sourceid says whether it
// was the XTEST pointer (xdotool, a driver) or a physical mouse. Movement outside a gesture is counted into an "idle"
// line from the window's own core motion events (pixels of the accelerated pointer). No key event is read.
// A raw motion event counts as a movement event only if valuator 0 or 1 is set in it (a scroll valuator alone does not).
// Closing the window (WM_DELETE_WINDOW, or its destruction) ends the run like --seconds does, reason "close". If the X
// connection is lost, an IO error handler writes the open gesture (end "exit") and the exit line ("connection_lost") and
// leaves; the pointer cannot be restored then, since nothing may call Xlib from that handler.
// Times are microseconds of CLOCK_MONOTONIC on receipt; a raw event's own server time (milliseconds) is logged beside it.
//
// Flags: --log PATH (required; JSON lines, truncated) --mode raw --k DEG (yaw degrees per count, default 0.05)
//        --seconds N (exit by itself, default 600) --events (also log every raw movement event).
// Build: cc -O2 -Wall -Wextra -Werror look_probe_x11.c -o rdx-look-probe -lX11 -lXi
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XInput2.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static const char *usage = "usage: rdx-look-probe --log PATH [--mode raw] [--k DEG] [--seconds N] [--events]\n";

enum { ButtonLeft, ButtonRight, ButtonMiddle, ButtonX1, ButtonX2, ButtonCount };
static const char *const ButtonNames[ButtonCount] = {"left", "right", "middle", "x1", "x2"};
enum { StripeCount = 36, MaxSources = 64, MaxXtest = 16, DeviceCache = 1024 };
enum { KindUnknown, KindMaster, KindSlave };
static const double StripeDegrees = 10.0, RingDegrees = 360.0, ScreenDegrees = 90.0, PitchLimit = 89.0;
static const long DrawIntervalMs = 8, IdlePollMs = 100;
// Segment bits a b c d e f g of a seven-segment digit, for 0 to 9.
static const unsigned char Segments[10] = {0x3F, 0x06, 0x5B, 0x4F, 0x66, 0x6D, 0x7D, 0x07, 0x7F, 0x6F};

static struct {
    FILE *log;
    Display *display;
    Window window, root;
    int xiOpcode, xiMajor, xiMinor, width, height;
    double k, seconds;
    int logsEvents;
    unsigned char kinds[DeviceCache];
    int xtestIds[MaxXtest], xtestCount;
    // The gesture in progress.
    int isGesture;
    long number;
    int pressX, pressY;
    uint64_t pressUs, firstUs, lastUs;
    unsigned long firstServerMs, lastServerMs;
    unsigned buttons;
    long events, xtestEvents;
    double rawDx, rawDy, accelDx, accelDy;
    int sourceIds[MaxSources];
    long sourceCounts[MaxSources];
    int sourceCount;
    // Movement outside any gesture, from the window's own motion events.
    long idleEvents;
    long idleDx, idleDy;
    int lastX, lastY, hasLast;
    // Rounded sums of finished gestures.
    long long totalDx, totalDy;
    int isFinished;
} P;

static volatile sig_atomic_t stopSignal;

// The build line has no -lm, so rounding and wrapping are done here.
static long long roundLl(double value) { return (long long)(value < 0 ? value - 0.5 : value + 0.5); }
static double clampPitch(double value) { return value < -PitchLimit ? -PitchLimit : value > PitchLimit ? PitchLimit : value; }
static double wrapDegrees(double value) {
    double wrapped = value - RingDegrees * (double)(long long)(value / RingDegrees);
    return wrapped < 0 ? wrapped + RingDegrees : wrapped;
}

static uint64_t monoUs(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (uint64_t)now.tv_sec * 1000000u + (uint64_t)now.tv_nsec / 1000u;
}

static void emit(const char *format, ...) {
    va_list arguments;
    va_start(arguments, format);
    vfprintf(P.log, format, arguments);
    va_end(arguments);
    fputc('\n', P.log);
    fflush(P.log);
}

static void onSignal(int number) { stopSignal = number; }

static void flushIdle(void) {
    if (!P.idleEvents) return;
    emit("{\"event\":\"idle\",\"events\":%ld,\"sum_dx\":%ld,\"sum_dy\":%ld,\"mono_us\":%llu}", P.idleEvents, P.idleDx, P.idleDy,
        (unsigned long long)monoUs());
    P.idleEvents = P.idleDx = P.idleDy = 0;
}

// A device is a master or a slave; a slave's name says whether it is the XTEST pointer.
static int deviceKind(int id) {
    if (id >= 0 && id < DeviceCache && P.kinds[id] != KindUnknown) return P.kinds[id];
    int count = 0;
    XIDeviceInfo *info = XIQueryDevice(P.display, id, &count);
    int kind = KindSlave;
    if (info && count > 0) {
        kind = info[0].use == XIMasterPointer || info[0].use == XIMasterKeyboard ? KindMaster : KindSlave;
        if (kind == KindSlave && info[0].use == XISlavePointer && info[0].name && strstr(info[0].name, "XTEST") &&
            P.xtestCount < MaxXtest) {
            P.xtestIds[P.xtestCount++] = id;
        }
    }
    if (info) XIFreeDeviceInfo(info);
    if (id >= 0 && id < DeviceCache) P.kinds[id] = (unsigned char)kind;
    return kind;
}

static int isXtest(int id) {
    for (int index = 0; index < P.xtestCount; index++) {
        if (P.xtestIds[index] == id) return 1;
    }
    return 0;
}

static void readDevices(void) {
    int count = 0;
    XIDeviceInfo *info = XIQueryDevice(P.display, XIAllDevices, &count);
    for (int index = 0; index < count; index++) deviceKind(info[index].deviceid);
    if (info) XIFreeDeviceInfo(info);
}

static int buttonIndex(unsigned detail) {
    switch (detail) {
    case 1: return ButtonLeft;
    case 2: return ButtonMiddle;
    case 3: return ButtonRight;
    case 8: return ButtonX1;
    case 9: return ButtonX2;
    default: return -1;
    }
}

static void printButtons(char *out, size_t size) {
    size_t used = 0;
    out[0] = 0;
    for (int button = 0; button < ButtonCount; button++) {
        if (!(P.buttons & (1u << button))) continue;
        used += (size_t)snprintf(out + used, size - used, "%s\"%s\"", used ? "," : "", ButtonNames[button]);
    }
}

static Cursor invisibleCursor(void) {
    static const char empty[1] = {0};
    Pixmap bitmap = XCreateBitmapFromData(P.display, P.window, empty, 1, 1);
    XColor black = {0, 0, 0, 0, 0, 0};
    Cursor cursor = XCreatePixmapCursor(P.display, bitmap, bitmap, &black, &black, 0, 0);
    XFreePixmap(P.display, bitmap);
    return cursor;
}

static void beginGesture(int x, int y) {
    flushIdle();
    P.number += 1;
    P.isGesture = 1;
    P.pressX = x;
    P.pressY = y;
    P.pressUs = monoUs();
    P.buttons = 1u << ButtonRight;
    P.events = P.xtestEvents = 0;
    P.rawDx = P.rawDy = P.accelDx = P.accelDy = 0;
    P.firstUs = P.lastUs = 0;
    P.firstServerMs = P.lastServerMs = 0;
    P.sourceCount = 0;
    const char *grabText = "ok";
    char grabNumber[16];
    Cursor hidden = invisibleCursor();
    int grabbed = XGrabPointer(P.display, P.window, False, ButtonPressMask | ButtonReleaseMask | PointerMotionMask,
        GrabModeAsync, GrabModeAsync, P.window, hidden, CurrentTime);
    XFreeCursor(P.display, hidden);
    if (grabbed != GrabSuccess) {
        fprintf(stderr, "the pointer grab was refused (%d)\n", grabbed);
        switch (grabbed) {
        case AlreadyGrabbed: grabText = "already_grabbed"; break;
        case GrabNotViewable: grabText = "not_viewable"; break;
        case GrabFrozen: grabText = "frozen"; break;
        case GrabInvalidTime: grabText = "invalid_time"; break;
        default:
            snprintf(grabNumber, sizeof grabNumber, "%d", grabbed);
            grabText = grabNumber;
        }
    }
    emit("{\"event\":\"press\",\"n\":%ld,\"button\":\"right\",\"mono_us\":%llu,\"x\":%d,\"y\":%d,\"grab\":\"%s\"}",
        P.number, (unsigned long long)P.pressUs, x, y, grabText);
}

// Writes the gesture line without calling Xlib, so the IO error handler can use it.
static void writeGesture(const char *end, uint64_t releaseUs) {
    P.isGesture = 0;
    long long dx = roundLl(P.rawDx), dy = roundLl(P.rawDy);
    P.totalDx += dx;
    P.totalDy += dy;
    char buttons[96], first[48] = "null", last[48] = "null", sources[MaxSources * 24] = "";
    printButtons(buttons, sizeof buttons);
    if (P.events) {
        snprintf(first, sizeof first, "%llu", (unsigned long long)P.firstUs);
        snprintf(last, sizeof last, "%llu", (unsigned long long)P.lastUs);
    }
    size_t used = 0;
    for (int index = 0; index < P.sourceCount; index++) {
        used += (size_t)snprintf(sources + used, sizeof sources - used, "%s\"%d\":%ld", used ? "," : "", P.sourceIds[index],
            P.sourceCounts[index]);
    }
    emit("{\"event\":\"gesture\",\"n\":%ld,\"button\":\"right\",\"events\":%ld,\"sum_dx\":%lld,\"sum_dy\":%lld,"
         "\"first_us\":%s,\"last_us\":%s,\"press_us\":%llu,\"release_us\":%llu,\"buttons_seen\":[%s],\"end\":\"%s\","
         "\"raw_exact_dx\":%.3f,\"raw_exact_dy\":%.3f,\"accel_sum_dx\":%.3f,\"accel_sum_dy\":%.3f,"
         "\"by_source\":{%s},\"xtest_events\":%ld,\"first_server_ms\":%lu,\"last_server_ms\":%lu}",
        P.number, P.events, dx, dy, first, last, (unsigned long long)P.pressUs, (unsigned long long)releaseUs, buttons, end,
        P.rawDx, P.rawDy, P.accelDx, P.accelDy, sources, P.xtestEvents, P.firstServerMs, P.lastServerMs);
}

// The line is written before the server is asked anything, so a connection lost during the cleanup still leaves it.
static void endGesture(const char *end) {
    writeGesture(end, monoUs());
    XUngrabPointer(P.display, CurrentTime);
    XWarpPointer(P.display, None, P.root, 0, 0, 0, 0, P.pressX, P.pressY);
    XFlush(P.display);
    P.lastX = P.pressX;
    P.lastY = P.pressY;
    P.hasLast = 1;
}

// The values of valuators 0 and 1 from a raw event's packed array (the packed array holds one value per set mask bit).
static void firstTwoValuators(const XIValuatorState *state, const double *packed, double out[2]) {
    int slot = 0;
    out[0] = out[1] = 0;
    for (int bit = 0; bit < state->mask_len * 8 && bit < 2; bit++) {
        if (!XIMaskIsSet(state->mask, bit)) continue;
        out[bit] = packed[slot++];
    }
}

static void countSource(int id) {
    for (int index = 0; index < P.sourceCount; index++) {
        if (P.sourceIds[index] == id) {
            P.sourceCounts[index] += 1;
            return;
        }
    }
    if (P.sourceCount < MaxSources) {
        P.sourceIds[P.sourceCount] = id;
        P.sourceCounts[P.sourceCount++] = 1;
    }
}

static void rawMotion(const XIRawEvent *raw, uint64_t when) {
    const XIValuatorState *valuators = &raw->valuators;
    if (valuators->mask_len <= 0 || !(XIMaskIsSet(valuators->mask, 0) || XIMaskIsSet(valuators->mask, 1))) return;
    double accel[2], plain[2];
    firstTwoValuators(&raw->valuators, raw->valuators.values, accel);
    firstTwoValuators(&raw->valuators, raw->raw_values, plain);
    if (!P.events) {
        P.firstUs = when;
        P.firstServerMs = (unsigned long)raw->time;
    }
    P.lastUs = when;
    P.lastServerMs = (unsigned long)raw->time;
    P.events += 1;
    P.rawDx += plain[0];
    P.rawDy += plain[1];
    P.accelDx += accel[0];
    P.accelDy += accel[1];
    countSource(raw->sourceid);
    if (isXtest(raw->sourceid)) P.xtestEvents += 1;
    if (P.logsEvents) {
        emit("{\"event\":\"move\",\"n\":%ld,\"mono_us\":%llu,\"dx\":%.3f,\"dy\":%.3f,\"sourceid\":%d,\"deviceid\":%d,"
             "\"server_ms\":%lu,\"raw_dx\":%.3f,\"raw_dy\":%.3f,\"accel_dx\":%.3f,\"accel_dy\":%.3f}",
            P.number, (unsigned long long)when, plain[0], plain[1], raw->sourceid, raw->deviceid, (unsigned long)raw->time,
            plain[0], plain[1], accel[0], accel[1]);
    }
}

static void rawEvent(const XIRawEvent *raw, int type) {
    if (!P.isGesture || deviceKind(raw->deviceid) != KindSlave) return;
    if (type == XI_RawMotion) {
        rawMotion(raw, monoUs());
    } else {
        int button = buttonIndex((unsigned)raw->detail);
        if (type == XI_RawButtonPress && button >= 0) P.buttons |= 1u << button;
    }
}

static void readGenericEvent(XEvent *event) {
    if (event->xcookie.extension != P.xiOpcode || !XGetEventData(P.display, &event->xcookie)) return;
    int type = event->xcookie.evtype;
    if (type == XI_RawMotion || type == XI_RawButtonPress || type == XI_RawButtonRelease) {
        rawEvent((const XIRawEvent *)event->xcookie.data, type);
    }
    XFreeEventData(P.display, &event->xcookie);
}

static void idleMotion(const XMotionEvent *motion) {
    if (P.isGesture) return;
    if (P.hasLast) {
        P.idleEvents += 1;
        P.idleDx += motion->x_root - P.lastX;
        P.idleDy += motion->y_root - P.lastY;
    }
    P.lastX = motion->x_root;
    P.lastY = motion->y_root;
    P.hasLast = 1;
}

static void buttonEdge(const XButtonEvent *button, int isDown) {
    int index = buttonIndex(button->button);
    uint64_t when = monoUs();
    if (index == ButtonRight) {
        if (isDown && !P.isGesture) beginGesture(button->x_root, button->y_root);
        else if (!isDown && P.isGesture) endGesture("release");
        return;
    }
    if (index < 0) return;
    emit("{\"event\":\"button\",\"button\":\"%s\",\"down\":%s,\"mono_us\":%llu,\"in_gesture\":%s}", ButtonNames[index],
        isDown ? "true" : "false", (unsigned long long)when, P.isGesture ? "true" : "false");
}

// ---- drawing ----

// One seven-segment glyph with its top-left corner at (x, y), height h; returns its advance.
static int segGlyph(Pixmap target, GC gc, int x, int y, int h, char symbol) {
    int w = h / 2, t = h / 8 > 2 ? h / 8 : 2, hh = (h - 3 * t) / 2;
    if (symbol == '.') {
        XFillRectangle(P.display, target, gc, x, y + h - t, (unsigned)t, (unsigned)t);
        return 2 * t;
    }
    unsigned char bits = symbol == '-' ? 0x40 : symbol >= '0' && symbol <= '9' ? Segments[symbol - '0'] : 0;
    if (bits & 0x01) XFillRectangle(P.display, target, gc, x + t, y, (unsigned)(w - 2 * t), (unsigned)t);
    if (bits & 0x02) XFillRectangle(P.display, target, gc, x + w - t, y + t, (unsigned)t, (unsigned)hh);
    if (bits & 0x04) XFillRectangle(P.display, target, gc, x + w - t, y + 2 * t + hh, (unsigned)t, (unsigned)hh);
    if (bits & 0x08) XFillRectangle(P.display, target, gc, x + t, y + h - t, (unsigned)(w - 2 * t), (unsigned)t);
    if (bits & 0x10) XFillRectangle(P.display, target, gc, x, y + 2 * t + hh, (unsigned)t, (unsigned)hh);
    if (bits & 0x20) XFillRectangle(P.display, target, gc, x, y + t, (unsigned)t, (unsigned)hh);
    if (bits & 0x40) XFillRectangle(P.display, target, gc, x + t, y + t + hh, (unsigned)(w - 2 * t), (unsigned)t);
    return w + t;
}

static int segWidth(const char *text, int h) {
    int t = h / 8 > 2 ? h / 8 : 2, total = 0;
    for (const char *symbol = text; *symbol; symbol++) total += *symbol == '.' ? 2 * t : h / 2 + t;
    return total;
}

static void segText(Pixmap target, GC gc, int x, int y, int h, const char *text) {
    for (const char *symbol = text; *symbol; symbol++) x += segGlyph(target, gc, x, y, h, *symbol);
}

static void drawFrame(Pixmap target, GC gc, XFontStruct *font, const unsigned long colours[4]) {
    long long runningDx = P.totalDx, runningDy = P.totalDy;
    if (P.isGesture) {
        runningDx += roundLl(P.rawDx);
        runningDy += roundLl(P.rawDy);
    }
    double yaw = P.k * (double)runningDx, pitch = clampPitch(P.k * (double)runningDy);
    double perDegree = (double)P.width / ScreenDegrees;
    int side = (int)(StripeDegrees * perDegree), numberHeight = P.height / 8;
    for (int stripe = 0; stripe < StripeCount; stripe++) {
        double angle = wrapDegrees(StripeDegrees * stripe - yaw);
        for (int wrap = 0; wrap < 2; wrap++) {
            int x = (int)((angle - wrap * RingDegrees) * perDegree);
            if (x + side < 0 || x > P.width) continue;
            XSetForeground(P.display, gc, colours[stripe % 2]);
            XFillRectangle(P.display, target, gc, x, 0, (unsigned)side, (unsigned)P.height);
            char label[8];
            snprintf(label, sizeof label, "%d", stripe);
            XSetForeground(P.display, gc, colours[2]);
            segText(target, gc, x + (side - segWidth(label, numberHeight)) / 2,
                P.height / 12, numberHeight, label);
        }
    }
    XSetForeground(P.display, gc, colours[2]);
    for (int line = -90; line <= 90; line += 10) {
        XFillRectangle(P.display, target, gc, 0, (int)(P.height / 2 + (line - pitch) * perDegree) - 1, (unsigned)P.width, 2);
    }
    char big[64], yawText[64], dyText[64], gestureText[64];
    snprintf(big, sizeof big, "%lld", runningDx);
    snprintf(yawText, sizeof yawText, "%.1f", yaw);
    snprintf(dyText, sizeof dyText, "%lld", runningDy);
    snprintf(gestureText, sizeof gestureText, "%ld", P.number);
    int bigHeight = P.height / 6, smallHeight = P.height / 28, pad = smallHeight, rowGap = smallHeight / 2;
    const char *labels[3] = {"YAW DEG ", "SUM DY ", "GESTURES "};
    const char *values[3] = {yawText, dyText, gestureText};
    int rowWidth[4], widest = segWidth(big, bigHeight);
    for (int row = 0; row < 3; row++) {
        rowWidth[row] = XTextWidth(font, labels[row], (int)strlen(labels[row])) + segWidth(values[row], smallHeight);
        if (rowWidth[row] > widest) widest = rowWidth[row];
    }
    const char *modeText = "MODE RAW";
    rowWidth[3] = XTextWidth(font, modeText, (int)strlen(modeText));
    if (rowWidth[3] > widest) widest = rowWidth[3];
    int panelWidth = widest + 2 * pad, panelHeight = bigHeight + 4 * (smallHeight + rowGap) + 2 * pad;
    int left = (P.width - panelWidth) / 2, top = (P.height - panelHeight) / 2;
    XSetForeground(P.display, gc, colours[3]);
    XFillRectangle(P.display, target, gc, left, top, (unsigned)panelWidth, (unsigned)panelHeight);
    XSetForeground(P.display, gc, colours[2]);
    segText(target, gc, left + (panelWidth - segWidth(big, bigHeight)) / 2, top + pad, bigHeight, big);
    int y = top + pad + bigHeight + rowGap;
    for (int row = 0; row < 3; row++) {
        int x = left + (panelWidth - rowWidth[row]) / 2;
        XDrawString(P.display, target, gc, x, y + smallHeight, labels[row], (int)strlen(labels[row]));
        segText(target, gc, x + XTextWidth(font, labels[row], (int)strlen(labels[row])), y, smallHeight, values[row]);
        y += smallHeight + rowGap;
    }
    XDrawString(P.display, target, gc, left + (panelWidth - rowWidth[3]) / 2, y + smallHeight, modeText, (int)strlen(modeText));
}

static void writeExit(const char *reason) {
    flushIdle();
    emit("{\"event\":\"exit\",\"reason\":\"%s\",\"gestures\":%ld,\"total_dx\":%lld,\"total_dy\":%lld,\"mono_us\":%llu}", reason,
        P.number, P.totalDx, P.totalDy, (unsigned long long)monoUs());
    fclose(P.log);
}

static void finish(const char *reason) {
    if (P.isFinished) return;
    P.isFinished = 1;
    if (P.isGesture) endGesture("exit");
    writeExit(reason);
}

// Xlib calls this when the connection is gone and expects it never to return. Only stdio and the clock are used here.
static int onIoError(Display *display) {
    (void)display;
    if (P.isFinished) _exit(0);
    P.isFinished = 1;
    if (P.isGesture) writeGesture("exit", monoUs());
    writeExit("connection_lost");
    _exit(1);
}

static int parseNumber(const char *text, double low, double high, double *number) {
    char *end = NULL;
    double parsed = strtod(text, &end);
    if (end == text || *end || !(parsed >= low && parsed <= high)) return 0;
    *number = parsed;
    return 1;
}

static int parseArguments(int count, char **values, const char **logPath) {
    P.k = 0.05;
    P.seconds = 600;
    for (int index = 1; index < count; index++) {
        const char *flag = values[index], *value = index + 1 < count ? values[index + 1] : NULL;
        if (!strcmp(flag, "--events")) P.logsEvents = 1;
        else if (!value) return 0;
        else if (!strcmp(flag, "--log")) *logPath = values[++index];
        else if (!strcmp(flag, "--mode") && !strcmp(value, "raw")) index++;
        else if (!strcmp(flag, "--k") && parseNumber(value, 1e-6, 1e6, &P.k)) index++;
        else if (!strcmp(flag, "--seconds") && parseNumber(value, 1, 86400, &P.seconds)) index++;
        else return 0;
    }
    return *logPath != NULL;
}

static int selectRawEvents(void) {
    int major = 2, minor = 2;
    if (XIQueryVersion(P.display, &major, &minor) != Success || major < 2 || (major == 2 && minor < 2)) {
        fputs("XInput 2.2 is required\n", stderr);
        return 0;
    }
    P.xiMajor = major;
    P.xiMinor = minor;
    unsigned char mask[XIMaskLen(XI_LASTEVENT)] = {0};
    XISetMask(mask, XI_RawMotion);
    XISetMask(mask, XI_RawButtonPress);
    XISetMask(mask, XI_RawButtonRelease);
    XIEventMask selection = {XIAllDevices, (int)sizeof mask, mask};
    XISelectEvents(P.display, P.root, &selection, 1);
    return 1;
}

static void sayReady(void) {
    struct timespec wall;
    uint64_t mono = monoUs();
    clock_gettime(CLOCK_REALTIME, &wall);
    char ids[MaxXtest * 12] = "";
    size_t used = 0;
    for (int index = 0; index < P.xtestCount; index++) {
        used += (size_t)snprintf(ids + used, sizeof ids - used, "%s%d", used ? "," : "", P.xtestIds[index]);
    }
    emit("{\"event\":\"ready\",\"tool\":\"look_probe\",\"platform\":\"linux\",\"mode\":\"raw\",\"k\":%.6f,\"pid\":%d,"
         "\"display\":{\"w\":%d,\"h\":%d,\"scale\":1.0},\"mono_us\":%llu,\"wall_us\":%lld,\"xi_version\":\"%d.%d\","
         "\"xtest_device_ids\":[%s]}",
        P.k, (int)getpid(), P.width, P.height, (unsigned long long)mono,
        (long long)wall.tv_sec * 1000000 + wall.tv_nsec / 1000, P.xiMajor, P.xiMinor, ids);
}

int main(int argc, char **argv) {
    const char *logPath = NULL;
    if (!parseArguments(argc, argv, &logPath) || !(P.log = fopen(logPath, "w"))) {
        fputs(usage, stderr);
        return 2;
    }
    P.display = XOpenDisplay(NULL);
    if (!P.display) {
        fputs("cannot open the X display\n", stderr);
        return 2;
    }
    int firstEvent, firstError;
    if (!XQueryExtension(P.display, "XInputExtension", &P.xiOpcode, &firstEvent, &firstError)) {
        fputs("the X server has no XInput extension\n", stderr);
        return 2;
    }
    int screen = DefaultScreen(P.display);
    P.root = RootWindow(P.display, screen);
    P.width = DisplayWidth(P.display, screen);
    P.height = DisplayHeight(P.display, screen);
    if (!selectRawEvents()) return 2;
    readDevices();
    P.window = XCreateSimpleWindow(P.display, P.root, 0, 0, (unsigned)P.width, (unsigned)P.height, 0, 0,
        BlackPixel(P.display, screen));
    XSelectInput(P.display, P.window, ButtonPressMask | ButtonReleaseMask | PointerMotionMask | ExposureMask | StructureNotifyMask);
    XStoreName(P.display, P.window, "RDX Look Probe");
    Atom deleteWindow = XInternAtom(P.display, "WM_DELETE_WINDOW", False);
    XSetWMProtocols(P.display, P.window, &deleteWindow, 1);
    XSetIOErrorHandler(onIoError);
    XMapRaised(P.display, P.window);
    Pixmap back = XCreatePixmap(P.display, P.window, (unsigned)P.width, (unsigned)P.height,
        (unsigned)DefaultDepth(P.display, screen));
    GC gc = XCreateGC(P.display, back, 0, NULL);
    XFontStruct *font = XLoadQueryFont(P.display, "fixed");
    if (!font) {
        fputs("the core font fixed is missing\n", stderr);
        return 2;
    }
    XSetFont(P.display, gc, font->fid);
    Colormap map = DefaultColormap(P.display, screen);
    const unsigned short palette[4][3] = {{0xD700, 0x2900, 0x2900}, {0x1C00, 0x7000, 0xD700}, {0xFFFF, 0xFFFF, 0xFFFF}, {0, 0, 0}};
    unsigned long colours[4];
    for (int index = 0; index < 4; index++) {
        XColor colour = {0, palette[index][0], palette[index][1], palette[index][2], DoRed | DoGreen | DoBlue, 0};
        XAllocColor(P.display, map, &colour);
        colours[index] = colour.pixel;
    }
    struct sigaction action;
    memset(&action, 0, sizeof action);
    action.sa_handler = onSignal;
    sigaction(SIGTERM, &action, NULL);
    sigaction(SIGINT, &action, NULL);
    XSync(P.display, False);
    sayReady();
    uint64_t started = monoUs();
    int isDirty = 1;
    struct pollfd connection = {ConnectionNumber(P.display), POLLIN, 0};
    const char *reason = NULL;
    while (!reason) {
        while (XPending(P.display)) {
            XEvent event;
            XNextEvent(P.display, &event);
            if (event.type == GenericEvent) readGenericEvent(&event);
            else if (event.type == ButtonPress || event.type == ButtonRelease) buttonEdge(&event.xbutton, event.type == ButtonPress);
            else if (event.type == MotionNotify) idleMotion(&event.xmotion);
            else if (event.type == ClientMessage && (Atom)event.xclient.data.l[0] == deleteWindow) reason = "close";
            else if (event.type == DestroyNotify && event.xdestroywindow.window == P.window) reason = "close";
            if (event.type != GenericEvent && event.type != MotionNotify) isDirty = 1;
            if (P.isGesture) isDirty = 1;
        }
        if (reason) break;
        if (isDirty) {
            drawFrame(back, gc, font, colours);
            XCopyArea(P.display, back, P.window, gc, 0, 0, (unsigned)P.width, (unsigned)P.height, 0, 0);
            XFlush(P.display);
            isDirty = 0;
        }
        if (stopSignal) reason = "signal";
        else if ((double)(monoUs() - started) / 1e6 >= P.seconds) reason = "seconds";
        else {
            poll(&connection, 1, (int)(P.isGesture ? DrawIntervalMs : IdlePollMs));
        }
    }
    finish(reason);
    XFreeFont(P.display, font);
    XFreeGC(P.display, gc);
    XCloseDisplay(P.display);
    return 0;
}
