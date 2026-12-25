// Development-only look probe for the pointer-lock programme (docs/superpowers/specs/2026-11-15-guest-pointer-lock-scope.md,
// section 3.2), the Win32 counterpart of look_probe.m and look_probe_x11.c: the same flags and the same JSON lines.
// A stand-in for a game: it reads the mouse the way games do and draws a camera, so a driver can check that known
// relative-movement sums reached an app unchanged. Never shipped.
//
// A borderless, topmost window on the primary monitor (physical pixels, per-monitor DPI aware v2) shows a ring of 36
// numbered stripes (stripe i covers yaw 10*i to 10*i+10 degrees; a screen width shows 90 degrees), offset by
// yaw = k * sum(dx) and pitch = k * sum(dy) over every gesture of the run, and the sums as numbers in the middle. A gesture
// runs from a right press on the window to its release. On the press the probe captures the mouse, hides the cursor and
// clips it to the window, as WoW does; on release it puts the cursor back at the press point and undoes all three.
//
// Raw input is registered for the mouse only (usage page 1, usage 2, no RIDEV_INPUTSINK, never the keyboard: a raw keyboard
// registration stops the process's own WH_KEYBOARD_LL hooks, see CLAUDE.md) in both modes, so every run reports both readings.
//   raw    the primary reading is WM_INPUT's relative lLastX/lLastY. Absolute events (MOUSE_MOVE_ABSOLUTE) are counted and
//          their first and last raw values logged, never summed. A packet with no motion and a button flag is a button
//          packet, not a movement event.
//   cursor WoW's default: on the press the cursor is set to the window centre, then every WM_MOUSEMOVE and every
//          millisecond a high-resolution waitable timer (the message loop waits on it with the queue) read GetCursorPos;
//          a difference from the centre is added to the sum and the cursor is set to the centre again. One last read is
//          taken just before the release. The raw reading of the same gesture is logged beside it, so one run shows
//          whether SetCursorPos itself makes raw input.
// "cursor_move_*" keys are WM_MOUSEMOVE position deltas inside the gesture, in either mode (with the cursor clipped and, in
// cursor mode, recentred they are only informative). Outside a gesture the primary reading (WM_MOUSEMOVE deltas in cursor
// mode) is counted into an "idle" line. No key event is read and only this window's own input is used.
// Raw mode's gesture window: the raw sums (and so the primary reading) cover exactly the WM_INPUT packets from the one carrying
// RI_MOUSE_RIGHT_BUTTON_DOWN to the one carrying RI_MOUSE_RIGHT_BUTTON_UP, movement in those two packets included, however
// WM_RBUTTONDOWN/UP order against WM_INPUT (the window messages usually come first). The cursor, clip, visibility and capture
// follow the window messages. If WM_RBUTTONUP comes while the raw window is still open, the cursor is restored at once but the
// gesture line waits for the raw up, at most RawUpGraceMs; a raw up that never comes, a focus loss or the exit ends it anyway.
// A gesture also ends, with end "focus_lost", when the window loses capture to another window, focus or activation, or
// WM_CANCELMODE arrives. In cursor mode the raw reading simply covers press to release as before.
// Times are microseconds of QueryPerformanceCounter on receipt; wall_us is GetSystemTimePreciseAsFileTime as Unix time.
// Closing the window (WM_CLOSE, as taskkill without /F sends) ends the run like --seconds does.
//
// Flags: --log PATH (required; JSON lines, truncated) --mode raw|cursor --k DEG (yaw degrees per count, default 0.05)
//        --seconds N (exit by itself, default 600) --events (also log every movement event).
// Build: cl /nologo /O2 /W4 /WX /EHsc look_probe_win.cpp user32.lib gdi32.lib
#ifndef UNICODE
#define UNICODE
#endif
#ifndef _UNICODE
#define _UNICODE
#endif
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <windowsx.h>
#include <shellapi.h>
#include <math.h>
#include <share.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#pragma comment(lib, "user32.lib")
#pragma comment(lib, "gdi32.lib")
#pragma comment(lib, "shell32.lib")
#pragma comment(linker, "/SUBSYSTEM:WINDOWS")

static const char *usage = "usage: rdx-look-probe --log PATH [--mode raw|cursor] [--k DEG] [--seconds N] [--events]\n";

enum Mode { ModeRaw, ModeCursor };
enum ButtonId { ButtonLeft, ButtonRight, ButtonMiddle, ButtonX1, ButtonX2, ButtonCount };
static const char *const ButtonNames[ButtonCount] = {"left", "right", "middle", "x1", "x2"};
enum TimerId { TimerReady = 1, TimerExpire, TimerRawUp };
static const UINT ReadyDelayMs = 500, RawUpGraceMs = 250;
static const double StripeDegrees = 10.0, RingDegrees = 360.0, ScreenDegrees = 90.0, PitchLimit = 89.0;
static const int StripeCount = 36;

static struct {
    FILE *log;
    HWND window;
    HANDLE pollTimer;
    Mode mode;
    bool logsEvents, isFinished, isHighResolutionTimer;
    double k, seconds;
    LARGE_INTEGER frequency;
    RECT monitor;
    UINT dpi;
    int width, height;
    HDC backDc;
    HBITMAP backBitmap;
    HFONT fontBig, fontSmall, fontNumber;
    // The gesture in progress.
    bool isGesture;
    long number;
    POINT press, centre;
    uint64_t pressUs, releaseUs;
    unsigned buttons;
    const char *endReason;
    // Raw mode: the raw right-button window is open; the gesture has ended but its line waits for the raw up.
    bool isRawOpen, isLinePending;
    // WM_INPUT's reading.
    long rawRelative, rawAbsolute, rawZero;
    long long rawDx, rawDy;
    bool hasRelative, hasAbsolute;
    uint64_t rawFirstUs, rawLastUs;
    LONG absFirst[2], absLast[2];
    // GetCursorPos's reading (cursor mode).
    long cursorNonzero, cursorRecentres;
    long long cursorDx, cursorDy;
    bool hasCursor;
    uint64_t cursorFirstUs, cursorLastUs;
    // WM_MOUSEMOVE position deltas.
    long moveEvents;
    long long moveDx, moveDy;
    POINT lastMove;
    bool hasLastMove;
    // Movement outside any gesture, by the mode's primary reading.
    long idleEvents;
    long long idleDx, idleDy;
    // Primary sums of finished gestures.
    long long totalDx, totalDy;
} app;

static uint64_t monoUs() {
    LARGE_INTEGER counter;
    QueryPerformanceCounter(&counter);
    uint64_t ticks = (uint64_t)counter.QuadPart, rate = (uint64_t)app.frequency.QuadPart;
    return ticks / rate * 1000000u + ticks % rate * 1000000u / rate;
}

static long long wallUs() {
    FILETIME fileTime;
    GetSystemTimePreciseAsFileTime(&fileTime);
    ULARGE_INTEGER hundredNanos;
    hundredNanos.LowPart = fileTime.dwLowDateTime;
    hundredNanos.HighPart = fileTime.dwHighDateTime;
    const ULONGLONG unixEpoch = 116444736000000000ULL;
    return (long long)((hundredNanos.QuadPart - unixEpoch) / 10u);
}

static void emit(const char *format, ...) {
    if (!app.log) return;
    va_list arguments;
    va_start(arguments, format);
    vfprintf(app.log, format, arguments);
    va_end(arguments);
    fputc('\n', app.log);
    fflush(app.log);
}

// The primary reading of the gesture in progress.
static void primarySum(long long *dx, long long *dy, long *events) {
    if (app.mode == ModeRaw) {
        *dx = app.rawDx;
        *dy = app.rawDy;
        *events = app.rawRelative;
    } else {
        *dx = app.cursorDx;
        *dy = app.cursorDy;
        *events = app.cursorNonzero;
    }
}

static void flushIdle() {
    if (!app.idleEvents) return;
    emit("{\"event\":\"idle\",\"events\":%ld,\"sum_dx\":%lld,\"sum_dy\":%lld,\"mono_us\":%llu}", app.idleEvents, app.idleDx,
        app.idleDy, (unsigned long long)monoUs());
    app.idleEvents = 0;
    app.idleDx = app.idleDy = 0;
}

// The raw reading is cleared after each gesture line, never at the press: a raw down may come before WM_RBUTTONDOWN.
static void resetRaw() {
    app.rawRelative = app.rawAbsolute = app.rawZero = 0;
    app.rawDx = app.rawDy = 0;
    app.hasRelative = app.hasAbsolute = false;
    app.absFirst[0] = app.absFirst[1] = app.absLast[0] = app.absLast[1] = 0;
}

static void writeGesture();

static void beginGesture(LPARAM position) {
    if (app.isLinePending) writeGesture();
    flushIdle();
    POINT where = {GET_X_LPARAM(position), GET_Y_LPARAM(position)};
    ClientToScreen(app.window, &where);
    app.press = where;
    app.pressUs = monoUs();
    app.number += 1;
    app.isGesture = true;
    app.buttons = 1u << ButtonRight;
    app.cursorNonzero = app.cursorRecentres = 0;
    app.cursorDx = app.cursorDy = 0;
    app.hasCursor = false;
    app.moveEvents = 0;
    app.moveDx = app.moveDy = 0;
    SetCapture(app.window);
    while (ShowCursor(FALSE) >= 0) {}
    RECT clip = {app.monitor.left, app.monitor.top, app.monitor.right, app.monitor.bottom};
    ClipCursor(&clip);
    if (app.mode == ModeCursor) SetCursorPos(app.centre.x, app.centre.y);
    emit("{\"event\":\"press\",\"n\":%ld,\"button\":\"right\",\"mono_us\":%llu,\"x\":%ld,\"y\":%ld}", app.number,
        (unsigned long long)app.pressUs, app.press.x, app.press.y);
}

// Reads where the cursor went since it was last at the centre and puts it back (cursor mode).
static void readCursor() {
    if (app.mode != ModeCursor || !app.isGesture) return;
    POINT now = {0, 0};
    if (!GetCursorPos(&now)) return;
    if (now.x == app.centre.x && now.y == app.centre.y) return;
    uint64_t when = monoUs();
    long dx = now.x - app.centre.x, dy = now.y - app.centre.y;
    if (!app.hasCursor) {
        app.hasCursor = true;
        app.cursorFirstUs = when;
    }
    app.cursorLastUs = when;
    app.cursorNonzero += 1;
    app.cursorDx += dx;
    app.cursorDy += dy;
    SetCursorPos(app.centre.x, app.centre.y);
    app.cursorRecentres += 1;
    if (app.logsEvents) {
        emit("{\"event\":\"move\",\"n\":%ld,\"mono_us\":%llu,\"dx\":%ld,\"dy\":%ld,\"source\":\"cursor\"}", app.number,
            (unsigned long long)when, dx, dy);
    }
}

static void printButtons(char *out, size_t size) {
    size_t used = 0;
    out[0] = 0;
    for (int button = 0; button < ButtonCount; button++) {
        if (!(app.buttons & (1u << button))) continue;
        int written = snprintf(out + used, size - used, "%s\"%s\"", used ? "," : "", ButtonNames[button]);
        if (written > 0) used += (size_t)written;
    }
}

static void writeGesture() {
    KillTimer(app.window, TimerRawUp);
    app.isLinePending = false;
    app.isRawOpen = false;
    long long dx = 0, dy = 0;
    long events = 0;
    primarySum(&dx, &dy, &events);
    app.totalDx += dx;
    app.totalDy += dy;
    bool isRaw = app.mode == ModeRaw;
    bool hasPrimary = isRaw ? app.hasRelative : app.hasCursor;
    unsigned long long first = isRaw ? app.rawFirstUs : app.cursorFirstUs, last = isRaw ? app.rawLastUs : app.cursorLastUs;
    char firstText[32] = "null", lastText[32] = "null", absFirst[48] = "null", absLast[48] = "null", buttons[96];
    if (hasPrimary) {
        snprintf(firstText, sizeof firstText, "%llu", first);
        snprintf(lastText, sizeof lastText, "%llu", last);
    }
    if (app.hasAbsolute) {
        snprintf(absFirst, sizeof absFirst, "[%ld,%ld]", app.absFirst[0], app.absFirst[1]);
        snprintf(absLast, sizeof absLast, "[%ld,%ld]", app.absLast[0], app.absLast[1]);
    }
    printButtons(buttons, sizeof buttons);
    emit("{\"event\":\"gesture\",\"n\":%ld,\"button\":\"right\",\"events\":%ld,\"sum_dx\":%lld,\"sum_dy\":%lld,"
         "\"first_us\":%s,\"last_us\":%s,\"press_us\":%llu,\"release_us\":%llu,\"buttons_seen\":[%s],\"end\":\"%s\","
         "\"raw_relative_events\":%ld,\"raw_absolute_events\":%ld,\"raw_abs_first\":%s,\"raw_abs_last\":%s,"
         "\"raw_zero_events\":%ld,\"raw_sum_dx\":%lld,\"raw_sum_dy\":%lld,"
         "\"cursor_reads_nonzero\":%ld,\"cursor_recentres\":%ld,"
         "\"cursor_move_events\":%ld,\"cursor_move_sum_dx\":%lld,\"cursor_move_sum_dy\":%lld}",
        app.number, events, dx, dy, firstText, lastText, (unsigned long long)app.pressUs, (unsigned long long)app.releaseUs,
        buttons, app.endReason, app.rawRelative, app.rawAbsolute, absFirst, absLast, app.rawZero, app.rawDx, app.rawDy,
        app.cursorNonzero, app.cursorRecentres, app.moveEvents, app.moveDx, app.moveDy);
    resetRaw();
}

// Puts the cursor back and ends the gesture. The line is written now, except that a release in raw mode waits for the raw up.
static void endGesture(const char *end) {
    readCursor();
    // Cleared before ReleaseCapture, which sends WM_CAPTURECHANGED back into the window procedure.
    app.isGesture = false;
    app.releaseUs = monoUs();
    app.endReason = end;
    SetCursorPos(app.press.x, app.press.y);
    ClipCursor(nullptr);
    while (ShowCursor(TRUE) < 0) {}
    ReleaseCapture();
    app.lastMove.x = app.press.x - app.monitor.left;
    app.lastMove.y = app.press.y - app.monitor.top;
    app.hasLastMove = true;
    if (app.mode == ModeRaw && app.isRawOpen && !strcmp(end, "release")) {
        app.isLinePending = true;
        SetTimer(app.window, TimerRawUp, RawUpGraceMs, nullptr);
        return;
    }
    writeGesture();
}

static void endGestureOnFocusLoss() {
    if (app.isGesture) endGesture("focus_lost");
}

static void noteButton(int button, bool isDown) {
    if (isDown && app.isGesture) app.buttons |= 1u << button;
    emit("{\"event\":\"button\",\"button\":\"%s\",\"down\":%s,\"mono_us\":%llu,\"in_gesture\":%s}", ButtonNames[button],
        isDown ? "true" : "false", (unsigned long long)monoUs(), app.isGesture ? "true" : "false");
}

static void rawButtons(USHORT flags) {
    if (!app.isGesture) return;
    if (flags & RI_MOUSE_LEFT_BUTTON_DOWN) app.buttons |= 1u << ButtonLeft;
    if (flags & RI_MOUSE_RIGHT_BUTTON_DOWN) app.buttons |= 1u << ButtonRight;
    if (flags & RI_MOUSE_MIDDLE_BUTTON_DOWN) app.buttons |= 1u << ButtonMiddle;
    if (flags & RI_MOUSE_BUTTON_4_DOWN) app.buttons |= 1u << ButtonX1;
    if (flags & RI_MOUSE_BUTTON_5_DOWN) app.buttons |= 1u << ButtonX2;
}

static void rawMovement(const RAWMOUSE &mouse) {
    bool isButtonPacket = mouse.lLastX == 0 && mouse.lLastY == 0 && mouse.usButtonFlags != 0;
    if (isButtonPacket) return;
    bool isAbsolute = (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) != 0;
    uint64_t when = monoUs();
    bool isCounted = app.mode == ModeRaw ? app.isRawOpen : app.isGesture;
    if (!isCounted) {
        if (app.mode == ModeRaw && !isAbsolute && !app.isGesture) {
            app.idleEvents += 1;
            app.idleDx += mouse.lLastX;
            app.idleDy += mouse.lLastY;
        }
        return;
    }
    if (isAbsolute) {
        if (!app.hasAbsolute) {
            app.hasAbsolute = true;
            app.absFirst[0] = mouse.lLastX;
            app.absFirst[1] = mouse.lLastY;
        }
        app.absLast[0] = mouse.lLastX;
        app.absLast[1] = mouse.lLastY;
        app.rawAbsolute += 1;
    } else {
        if (!app.hasRelative) {
            app.hasRelative = true;
            app.rawFirstUs = when;
        }
        app.rawLastUs = when;
        app.rawRelative += 1;
        app.rawDx += mouse.lLastX;
        app.rawDy += mouse.lLastY;
        if (mouse.lLastX == 0 && mouse.lLastY == 0) app.rawZero += 1;
    }
    if (app.logsEvents) {
        emit("{\"event\":\"move\",\"n\":%ld,\"mono_us\":%llu,\"dx\":%ld,\"dy\":%ld,\"source\":\"raw\",\"flags\":%u,"
             "\"abs\":%s,\"x\":%ld,\"y\":%ld}", app.number, (unsigned long long)when, mouse.lLastX, mouse.lLastY,
            (unsigned)mouse.usFlags, isAbsolute ? "true" : "false", mouse.lLastX, mouse.lLastY);
    }
}

static void rawMouse(const RAWMOUSE &mouse) {
    rawButtons(mouse.usButtonFlags);
    bool isRaw = app.mode == ModeRaw;
    if (isRaw && (mouse.usButtonFlags & RI_MOUSE_RIGHT_BUTTON_DOWN)) {
        if (app.isLinePending) writeGesture();
        app.isRawOpen = true;
    }
    rawMovement(mouse);
    if (isRaw && (mouse.usButtonFlags & RI_MOUSE_RIGHT_BUTTON_UP)) {
        app.isRawOpen = false;
        if (app.isLinePending) writeGesture();
        else if (!app.isGesture) resetRaw();
    }
}

static void rawInput(HRAWINPUT handle) {
    RAWINPUT input;
    UINT size = sizeof input;
    if (GetRawInputData(handle, RID_INPUT, &input, &size, sizeof(RAWINPUTHEADER)) == (UINT)-1) return;
    if (input.header.dwType == RIM_TYPEMOUSE) rawMouse(input.data.mouse);
}

static void mouseMoved(LPARAM position) {
    POINT point = {GET_X_LPARAM(position), GET_Y_LPARAM(position)};
    long dx = app.hasLastMove ? point.x - app.lastMove.x : 0, dy = app.hasLastMove ? point.y - app.lastMove.y : 0;
    app.lastMove = point;
    app.hasLastMove = true;
    if (!app.isGesture) {
        if (app.mode == ModeCursor && (dx || dy)) {
            app.idleEvents += 1;
            app.idleDx += dx;
            app.idleDy += dy;
        }
        return;
    }
    app.moveEvents += 1;
    app.moveDx += dx;
    app.moveDy += dy;
    readCursor();
}

// ---- drawing ----

static void drawNumber(HDC dc, int centreX, int top, const char *text) {
    SetTextAlign(dc, TA_CENTER | TA_TOP);
    TextOutA(dc, centreX, top, text, (int)strlen(text));
}

static void drawFrame(HDC dc) {
    long long runningDx = app.totalDx, runningDy = app.totalDy;
    if (app.isGesture) {
        long long dx = 0, dy = 0;
        long events = 0;
        primarySum(&dx, &dy, &events);
        runningDx += dx;
        runningDy += dy;
    }
    double yaw = app.k * (double)runningDx, pitch = app.k * (double)runningDy;
    if (pitch > PitchLimit) pitch = PitchLimit;
    if (pitch < -PitchLimit) pitch = -PitchLimit;
    double perDegree = (double)app.width / ScreenDegrees;
    int side = (int)(StripeDegrees * perDegree);
    HBRUSH brushes[2] = {CreateSolidBrush(RGB(214, 41, 41)), CreateSolidBrush(RGB(28, 112, 214))};
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, RGB(255, 255, 255));
    SelectObject(dc, app.fontNumber);
    for (int stripe = 0; stripe < StripeCount; stripe++) {
        double angle = fmod(StripeDegrees * stripe - yaw, RingDegrees);
        if (angle < 0) angle += RingDegrees;
        for (int wrap = 0; wrap < 2; wrap++) {
            int x = (int)((angle - wrap * RingDegrees) * perDegree);
            if (x + side < 0 || x > app.width) continue;
            RECT band = {x, 0, x + side, app.height};
            FillRect(dc, &band, brushes[stripe % 2]);
            char label[16];
            snprintf(label, sizeof label, "%d", stripe);
            drawNumber(dc, x + side / 2, app.height / 12, label);
        }
    }
    DeleteObject(brushes[0]);
    DeleteObject(brushes[1]);
    HBRUSH white = (HBRUSH)GetStockObject(WHITE_BRUSH);
    for (int line = -90; line <= 90; line += 10) {
        int y = (int)(app.height / 2 + (line - pitch) * perDegree) - 1;
        RECT rule = {0, y, app.width, y + 2};
        FillRect(dc, &rule, white);
    }
    char big[64], detail[160];
    snprintf(big, sizeof big, "%lld", runningDx);
    snprintf(detail, sizeof detail, "yaw %.1f deg   dy %lld   %s   gestures %ld", yaw, runningDy,
        app.mode == ModeRaw ? "raw" : "cursor", app.number);
    SIZE bigExtent = {0, 0}, smallExtent = {0, 0};
    SelectObject(dc, app.fontBig);
    GetTextExtentPoint32A(dc, big, (int)strlen(big), &bigExtent);
    SelectObject(dc, app.fontSmall);
    GetTextExtentPoint32A(dc, detail, (int)strlen(detail), &smallExtent);
    int pad = app.height / 28, panelWidth = (int)(bigExtent.cx > smallExtent.cx ? bigExtent.cx : smallExtent.cx) + 2 * pad;
    int panelHeight = (int)(bigExtent.cy + smallExtent.cy) + 2 * pad;
    RECT panel = {(app.width - panelWidth) / 2, (app.height - panelHeight) / 2, 0, 0};
    panel.right = panel.left + panelWidth;
    panel.bottom = panel.top + panelHeight;
    FillRect(dc, &panel, (HBRUSH)GetStockObject(BLACK_BRUSH));
    SelectObject(dc, app.fontBig);
    drawNumber(dc, (panel.left + panel.right) / 2, panel.top + pad, big);
    SelectObject(dc, app.fontSmall);
    drawNumber(dc, (panel.left + panel.right) / 2, panel.top + pad + (int)bigExtent.cy, detail);
}

static void paint(HDC dc) {
    if (!app.backDc) {
        app.backDc = CreateCompatibleDC(dc);
        app.backBitmap = CreateCompatibleBitmap(dc, app.width, app.height);
        SelectObject(app.backDc, app.backBitmap);
    }
    drawFrame(app.backDc);
    BitBlt(dc, 0, 0, app.width, app.height, app.backDc, 0, 0, SRCCOPY);
}

static void redraw() { InvalidateRect(app.window, nullptr, FALSE); }

static HFONT makeFont(int pixels) {
    return CreateFontW(-pixels, 0, 0, 0, FW_BOLD, FALSE, FALSE, FALSE, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, FF_DONTCARE, L"Segoe UI");
}

static void finish(const char *reason) {
    if (app.isFinished) return;
    app.isFinished = true;
    if (app.isGesture) endGesture("exit");
    if (app.isLinePending) writeGesture();
    flushIdle();
    emit("{\"event\":\"exit\",\"reason\":\"%s\",\"gestures\":%ld,\"total_dx\":%lld,\"total_dy\":%lld,\"mono_us\":%llu}", reason,
        app.number, app.totalDx, app.totalDy, (unsigned long long)monoUs());
    fclose(app.log);
    app.log = nullptr;
}

static void sayReady() {
    uint64_t mono = monoUs();
    long long wall = wallUs();
    const char *poll = app.mode != ModeCursor ? "none" : app.isHighResolutionTimer ? "waitable_timer_1ms_highres" : "waitable_timer_1ms";
    emit("{\"event\":\"ready\",\"tool\":\"look_probe\",\"platform\":\"windows\",\"mode\":\"%s\",\"k\":%.6f,\"pid\":%lu,"
         "\"display\":{\"w\":%d,\"h\":%d,\"scale\":%.2f},\"mono_us\":%llu,\"wall_us\":%lld,\"dpi\":%u,\"poll\":\"%s\"}",
        app.mode == ModeRaw ? "raw" : "cursor", app.k, GetCurrentProcessId(), app.width, app.height, app.dpi / 96.0,
        (unsigned long long)mono, wall, app.dpi, poll);
}

static LRESULT CALLBACK windowProc(HWND window, UINT message, WPARAM wParam, LPARAM lParam) {
    switch (message) {
    case WM_INPUT:
        rawInput((HRAWINPUT)lParam);
        redraw();
        break;
    case WM_RBUTTONDOWN:
        if (!app.isGesture) beginGesture(lParam);
        redraw();
        return 0;
    case WM_RBUTTONUP:
        if (app.isGesture) endGesture("release");
        redraw();
        return 0;
    case WM_CANCELMODE:
    case WM_KILLFOCUS:
        endGestureOnFocusLoss();
        break;
    case WM_CAPTURECHANGED:
        if (reinterpret_cast<HWND>(lParam) != window) endGestureOnFocusLoss();
        break;
    case WM_ACTIVATE:
        if (LOWORD(wParam) == WA_INACTIVE) endGestureOnFocusLoss();
        break;
    case WM_LBUTTONDOWN:
        noteButton(ButtonLeft, true);
        return 0;
    case WM_LBUTTONUP:
        noteButton(ButtonLeft, false);
        return 0;
    case WM_MBUTTONDOWN:
        noteButton(ButtonMiddle, true);
        return 0;
    case WM_MBUTTONUP:
        noteButton(ButtonMiddle, false);
        return 0;
    case WM_XBUTTONDOWN:
    case WM_XBUTTONUP:
        noteButton(GET_XBUTTON_WPARAM(wParam) == XBUTTON1 ? ButtonX1 : ButtonX2, message == WM_XBUTTONDOWN);
        return TRUE;
    case WM_MOUSEMOVE:
        mouseMoved(lParam);
        return 0;
    case WM_TIMER:
        if (wParam == (WPARAM)TimerReady) {
            KillTimer(window, TimerReady);
            sayReady();
            redraw();
        } else if (wParam == (WPARAM)TimerRawUp) {
            if (app.isLinePending) writeGesture();
        } else if (wParam == (WPARAM)TimerExpire) {
            KillTimer(window, TimerExpire);
            finish("seconds");
            DestroyWindow(window);
        }
        return 0;
    case WM_CLOSE:
        finish("close");
        DestroyWindow(window);
        return 0;
    case WM_ERASEBKGND:
        return 1;
    case WM_PAINT: {
        PAINTSTRUCT painting;
        HDC dc = BeginPaint(window, &painting);
        paint(dc);
        EndPaint(window, &painting);
        return 0;
    }
    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(window, message, wParam, lParam);
}

static bool parseNumber(const wchar_t *text, double low, double high, double *number) {
    wchar_t *end = nullptr;
    double parsed = wcstod(text, &end);
    if (end == text || *end || !(parsed >= low && parsed <= high)) return false;
    *number = parsed;
    return true;
}

// Parses the flags; the log path, or nullptr on a usage error.
static const wchar_t *parseArguments(int count, wchar_t **values) {
    const wchar_t *logPath = nullptr;
    for (int index = 1; index < count; index++) {
        const wchar_t *flag = values[index], *value = index + 1 < count ? values[index + 1] : nullptr;
        if (!wcscmp(flag, L"--events")) app.logsEvents = true;
        else if (!value) return nullptr;
        else if (!wcscmp(flag, L"--log")) logPath = values[++index];
        else if (!wcscmp(flag, L"--mode") && (!wcscmp(value, L"raw") || !wcscmp(value, L"cursor"))) {
            app.mode = !wcscmp(value, L"cursor") ? ModeCursor : ModeRaw;
            index++;
        }
        else if (!wcscmp(flag, L"--k") && parseNumber(value, 1e-6, 1e6, &app.k)) index++;
        else if (!wcscmp(flag, L"--seconds") && parseNumber(value, 1, 86400, &app.seconds)) index++;
        else return nullptr;
    }
    return logPath;
}

static bool createWindow(HINSTANCE instance) {
    const POINT origin = {0, 0};
    HMONITOR monitor = MonitorFromPoint(origin, MONITOR_DEFAULTTOPRIMARY);
    MONITORINFO info = {};
    info.cbSize = sizeof info;
    if (!GetMonitorInfoW(monitor, &info)) return false;
    app.monitor = info.rcMonitor;
    app.width = app.monitor.right - app.monitor.left;
    app.height = app.monitor.bottom - app.monitor.top;
    app.centre.x = app.monitor.left + app.width / 2;
    app.centre.y = app.monitor.top + app.height / 2;
    WNDCLASSEXW windowClass = {};
    windowClass.cbSize = sizeof windowClass;
    windowClass.lpfnWndProc = windowProc;
    windowClass.hInstance = instance;
    windowClass.hCursor = LoadCursor(nullptr, IDC_ARROW);
    windowClass.lpszClassName = L"RDXLookProbe";
    if (!RegisterClassExW(&windowClass)) return false;
    app.window = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, windowClass.lpszClassName, L"RDX Look Probe", WS_POPUP,
        app.monitor.left, app.monitor.top, app.width, app.height, nullptr, nullptr, instance, nullptr);
    if (!app.window) return false;
    app.dpi = GetDpiForWindow(app.window);
    app.fontBig = makeFont(app.height / 6);
    app.fontSmall = makeFont(app.height / 28);
    app.fontNumber = makeFont(app.height / 8 < app.width / 18 ? app.height / 8 : app.width / 18);
    RAWINPUTDEVICE mouse = {0x01, 0x02, 0, app.window};
    return RegisterRawInputDevices(&mouse, 1, sizeof mouse) != FALSE;
}

// A 1 ms periodic waitable timer for the cursor reads: high resolution where Windows has it, else the ordinary one.
static void startPollTimer() {
    if (app.mode != ModeCursor) return;
    app.pollTimer = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    app.isHighResolutionTimer = app.pollTimer != nullptr;
    if (!app.pollTimer) app.pollTimer = CreateWaitableTimerExW(nullptr, nullptr, 0, TIMER_ALL_ACCESS);
    if (!app.pollTimer) return;
    LARGE_INTEGER first;
    first.QuadPart = -10000;
    SetWaitableTimer(app.pollTimer, &first, 1, nullptr, nullptr, FALSE);
}

static int fail(const char *message) {
    fputs(message, stderr);
    return 2;
}

// The message loop waits on the poll timer and the queue together, so cursor reads never wait behind painting.
static void pumpMessages() {
    for (;;) {
        DWORD handleCount = app.pollTimer ? 1u : 0u;
        DWORD woke = MsgWaitForMultipleObjectsEx(handleCount, handleCount ? &app.pollTimer : nullptr, INFINITE, QS_ALLINPUT,
            MWMO_INPUTAVAILABLE);
        if (woke == WAIT_FAILED) return;
        if (handleCount && woke == WAIT_OBJECT_0) readCursor();
        MSG message;
        while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
            if (message.message == WM_QUIT) return;
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

static int run(HINSTANCE instance) {
    QueryPerformanceFrequency(&app.frequency);
    if (!createWindow(instance)) return fail("the look probe window could not be created\n");
    startPollTimer();
    ShowWindow(app.window, SW_SHOW);
    SetForegroundWindow(app.window);
    redraw();
    SetTimer(app.window, TimerReady, ReadyDelayMs, nullptr);
    SetTimer(app.window, TimerExpire, (UINT)(app.seconds * 1000), nullptr);
    pumpMessages();
    return 0;
}

int WINAPI wWinMain(HINSTANCE instance, HINSTANCE previous, PWSTR commandLine, int showCommand) {
    (void)previous;
    (void)commandLine;
    (void)showCommand;
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    app.k = 0.05;
    app.seconds = 600;
    app.mode = ModeRaw;
    int count = 0;
    wchar_t **values = CommandLineToArgvW(GetCommandLineW(), &count);
    const wchar_t *logPath = values ? parseArguments(count, values) : nullptr;
    if (!logPath) return fail(usage);
    // A driver may read the log while the probe runs, and _wfopen opens a file unshared, so share it explicitly.
    app.log = _wfsopen(logPath, L"w", _SH_DENYNO);
    LocalFree(values);
    if (!app.log) return fail(usage);
    int code = run(instance);
    finish("close");
    return code;
}
