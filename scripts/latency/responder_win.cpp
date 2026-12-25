// Development-only latency responder for a Windows host: the Win32 counterpart of responder.m, driven by
// scripts/latency_windows.py (docs/latency-windows.md). It takes the same flags and logs the same JSON events.
// A borderless, topmost window on the primary monitor whose square flips between black and white on each F13 press
// (or each click with --toggle click, or each pointer move with --toggle move) and logs host-clock timings as JSON lines.
// With --pattern text the window also shows a full-window text image that swaps with its exact inverse on every flip.
// --pattern busy adds a band (--band) of text that DirectComposition scrolls at display rate, so every composite
// changes and the host captures and encodes all the time, without the responder drawing per frame.
//
// Differences from responder.m, all forced by Windows:
// - Keys arrive through Raw Input with RIDEV_INPUTSINK, so they count without focus. Only the probe key, F13, flips
//   (responder.m flips on any key): a sink also sees every other key typed on the PC. Raw input has no repeat flag, so
//   a press counts only after the key was released.
// - Event times are GetMessageTime against GetTickCount64, in seconds with millisecond units, but both advance only on
//   the system tick (10-16 ms), so host.event_dispatch is coarse on Windows.
// - --rect, --square and --band are thousandths of the primary monitor in physical pixels (per-monitor DPI aware v2);
//   the Windows host captures that monitor. The ready event adds its size, refresh rate and DPI.
// - SetThreadExecutionState keeps the display on for the run, instead of caffeinate.
// Build (latency_windows.py does it through vcvars64): cl /nologo /O2 /W4 /WX /EHsc responder_win.cpp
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
#include <shellscalingapi.h>
#include <d3d11.h>
#include <dcomp.h>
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
#pragma comment(lib, "shcore.lib")
#pragma comment(lib, "d3d11.lib")
#pragma comment(lib, "dxgi.lib")
#pragma comment(lib, "dcomp.lib")
#pragma comment(linker, "/SUBSYSTEM:WINDOWS")

static const char *usage = "usage: rdx-latency-responder --log PATH [--rect x0,y0,x1,y1] [--toggle key|click|move] "
    "[--pattern solid|text|busy] [--square cx,cy,side] [--band x0,y0,x1,y1] [--seconds N]\n";

enum Toggle { ToggleKey, ToggleClick, ToggleMove };
// A rectangle in thousandths of the primary monitor, top-left origin.
struct Unit { int x0, y0, x1, y1; };
// The text pattern's flipping square in thousandths of the primary monitor: centre, and side as thousandths of its width.
struct Square { int cx, cy, side; };
// The busy band scrolls by one tile height per period.
static const double BandPeriodSeconds = 4.0;
static const uint32_t TextSeed = 0x52445831, BandSeed = 0x42414e44;
// F13's set-1 scan code, which the Windows host injects for the probe key.
static const USHORT F13ScanCode = 0x64;
enum Timer { TimerReady = 1, TimerExpire, TimerPrewarm, TimerBand };
static const UINT ReadyDelayMs = 500, PrewarmStepMs = 150, BandCheckMs = 250;

static struct {
    FILE *log;
    HWND window;
    Toggle toggleOn;
    bool showsText, busy, isWhite, f13Down;
    unsigned long toggles;
    POINT lastMove;
    Unit unit, unitBand;
    Square square;
    double seconds;
    RECT monitor;
    DWORD refreshHz;
    UINT dpi;
    RECT windowRect, squareRect, bandRect;
    HDC images[2];
    HBITMAP bitmaps[2];
    int prewarmSteps;
    // The busy band: DirectComposition objects kept alive for the whole run.
    ID3D11Device *d3d;
    ID3D11DeviceContext *d3dContext;
    IDCompositionDevice *dcomp;
    IDCompositionTarget *target;
    IDCompositionVisual *bandRoot, *bandStrip;
    IDCompositionSurface *bandSurface;
    IDCompositionAnimation *bandScroll;
    bool bandReady;
    double bandFraction;
    long bandFps;
    uint64_t bandSample;
} app;

static void emit(const char *format, ...) {
    if (!app.log) return;
    va_list arguments;
    va_start(arguments, format);
    vfprintf(app.log, format, arguments);
    va_end(arguments);
    fputc('\n', app.log);
    fflush(app.log);
}

static double uptimeNow() { return (double)GetTickCount64() / 1000.0; }

// GetMessageTime is the low 32 bits of the tick count when the message was posted; widen it against the 64-bit count.
static double messageUptime() {
    ULONGLONG now = GetTickCount64();
    DWORD elapsed = (DWORD)now - (DWORD)GetMessageTime();
    return (double)(now - elapsed) / 1000.0;
}

static void state(const char *name) {
    char band[160] = "";
    if (app.bandReady) {
        snprintf(band, sizeof band, ",\"band_fraction\":%.3f,\"band_period_s\":%.3f,\"band_fps\":%ld",
            app.bandFraction, BandPeriodSeconds, app.bandFps);
    }
    bool isKey = app.window && GetForegroundWindow() == app.window;
    emit("{\"event\":\"%s\",\"pid\":%lu,\"key\":%s,\"active\":%s,\"uptime\":%.6f,\"display_width\":%ld,\"display_height\":%ld,\"refresh_hz\":%lu,\"dpi\":%u%s}",
        name, GetCurrentProcessId(), isKey ? "true" : "false", isKey ? "true" : "false", uptimeNow(),
        app.monitor.right - app.monitor.left, app.monitor.bottom - app.monitor.top, app.refreshHz, app.dpi, band);
}

// A fixed-seed xorshift generator, so every run shows the same image (the same as responder.m's).
static uint32_t nextRandom(uint32_t *seed) {
    uint32_t value = *seed;
    value ^= value << 13;
    value ^= value >> 17;
    value ^= value << 5;
    return *seed = value;
}

// Dense, varied, code-like text with responder.m's seed, alphabet and draw order, at the monitor's scale.
static void drawText(HDC dc, int width, int height, uint32_t seed, double scale) {
    static const char alphabet[] = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789{}()[];:.,=+-*/<>_";
    enum { MAX_WORD = 10, LINE_HEIGHT = 14, INDENT = 16, FONT_SIZE = 11 };
    static const COLORREF colors[] = {RGB(0, 0, 0), RGB(26, 51, 179), RGB(153, 26, 26), RGB(26, 115, 38), RGB(115, 38, 140)};
    const int lineHeight = (int)lround(LINE_HEIGHT * scale), indentUnit = (int)lround(INDENT * scale);
    HFONT font = CreateFontW(-(int)lround(FONT_SIZE * scale), 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE, DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, FIXED_PITCH | FF_MODERN, L"Consolas");
    HGDIOBJ previous = SelectObject(dc, font);
    SIZE advance = {0, 0};
    GetTextExtentPoint32A(dc, "0", 1, &advance);
    RECT all = {0, 0, width, height};
    FillRect(dc, &all, (HBRUSH)GetStockObject(WHITE_BRUSH));
    SetBkMode(dc, TRANSPARENT);
    SetTextAlign(dc, TA_BASELINE | TA_LEFT);
    uint32_t state = seed;
    for (int baseline = lineHeight; advance.cx > 0 && baseline < height; baseline += lineHeight) {
        int indent = (int)(nextRandom(&state) % 6) * indentUnit;
        size_t columns = width > indent ? (size_t)((width - indent) / advance.cx) : 0, used = 0;
        int x = indent;
        while (used + MAX_WORD + 1 <= columns) {
            char word[MAX_WORD + 2] = {0};
            size_t length = 1 + nextRandom(&state) % MAX_WORD;
            for (size_t index = 0; index < length; index++) word[index] = alphabet[nextRandom(&state) % (sizeof alphabet - 1)];
            word[length] = ' ';
            used += length + 1;
            SetTextColor(dc, colors[nextRandom(&state) % (sizeof colors / sizeof colors[0])]);
            TextOutA(dc, x, baseline, word, (int)length + 1);
            x += (int)(length + 1) * advance.cx;
        }
    }
    SelectObject(dc, previous);
    DeleteObject(font);
}

// A top-down 32-bit BGRA DIB section selected into a memory DC; its pixels at *bits.
static HDC dibContext(int width, int height, HBITMAP *bitmap, uint32_t **bits) {
    BITMAPINFO info = {};
    info.bmiHeader.biSize = sizeof info.bmiHeader;
    info.bmiHeader.biWidth = width;
    info.bmiHeader.biHeight = -height;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB;
    void *pixels = nullptr;
    *bitmap = CreateDIBSection(nullptr, &info, DIB_RGB_COLORS, &pixels, nullptr, 0);
    if (!*bitmap || !pixels) return nullptr;
    HDC dc = CreateCompatibleDC(nullptr);
    if (!dc) return nullptr;
    SelectObject(dc, *bitmap);
    *bits = (uint32_t *)pixels;
    return dc;
}

static double monitorScale() { return app.dpi / 96.0; }

// Renders the text image and its exact inverse once, so a flip copies a finished image and draws nothing new.
static bool prepareText(int width, int height) {
    uint32_t *normal = nullptr, *inverse = nullptr;
    app.images[0] = dibContext(width, height, &app.bitmaps[0], &normal);
    app.images[1] = dibContext(width, height, &app.bitmaps[1], &inverse);
    if (!app.images[0] || !app.images[1]) return false;
    drawText(app.images[0], width, height, TextSeed, monitorScale());
    GdiFlush();
    for (size_t index = 0; index < (size_t)width * (size_t)height; index++) inverse[index] = normal[index] ^ 0x00FFFFFF;
    return true;
}

static RECT unitRect(const Unit &unit) {
    LONG width = app.monitor.right - app.monitor.left, height = app.monitor.bottom - app.monitor.top;
    RECT rect = {app.monitor.left + MulDiv(unit.x0, width, 1000), app.monitor.top + MulDiv(unit.y0, height, 1000),
        app.monitor.left + MulDiv(unit.x1, width, 1000), app.monitor.top + MulDiv(unit.y1, height, 1000)};
    return rect;
}

static bool containsRect(const RECT &outer, const RECT &inner) {
    return inner.left >= outer.left && inner.top >= outer.top && inner.right <= outer.right && inner.bottom <= outer.bottom;
}

// The square in window coordinates; false when it does not fit inside the window.
static bool placeSquare() {
    LONG width = app.monitor.right - app.monitor.left, height = app.monitor.bottom - app.monitor.top;
    LONG side = MulDiv(app.square.side, width, 1000);
    LONG cx = app.monitor.left + MulDiv(app.square.cx, width, 1000) - app.windowRect.left;
    LONG cy = app.monitor.top + MulDiv(app.square.cy, height, 1000) - app.windowRect.top;
    RECT square = {cx - side / 2, cy - side / 2, cx - side / 2 + side, cy - side / 2 + side};
    RECT client = {0, 0, app.windowRect.right - app.windowRect.left, app.windowRect.bottom - app.windowRect.top};
    app.squareRect = square;
    return containsRect(client, square);
}

#define CHECK(call) do { if (FAILED(call)) return false; } while (0)

// The busy band: two copies of one text tile in a strip that an IDCompositionAnimation moves by one tile height per
// period, repeating, so the compositor changes the band on every frame without the responder drawing. False when it
// leaves the window, touches the square, or DirectComposition is unavailable.
static bool addBand() {
    RECT band = unitRect(app.unitBand);
    OffsetRect(&band, -app.windowRect.left, -app.windowRect.top);
    RECT client = {0, 0, app.windowRect.right - app.windowRect.left, app.windowRect.bottom - app.windowRect.top};
    RECT overlap;
    if (!containsRect(client, band) || IntersectRect(&overlap, &band, &app.squareRect)) return false;
    app.bandRect = band;
    int width = band.right - band.left, height = band.bottom - band.top;
    HBITMAP tileBitmap = nullptr;
    uint32_t *tile = nullptr;
    HDC tileContext = dibContext(width, height, &tileBitmap, &tile);
    if (!tileContext) return false;
    drawText(tileContext, width, height, BandSeed, monitorScale());
    GdiFlush();
    CHECK(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0,
        D3D11_SDK_VERSION, &app.d3d, nullptr, &app.d3dContext));
    IDXGIDevice *dxgi = nullptr;
    CHECK(app.d3d->QueryInterface(__uuidof(IDXGIDevice), (void **)&dxgi));
    HRESULT created = DCompositionCreateDevice(dxgi, __uuidof(IDCompositionDevice), (void **)&app.dcomp);
    dxgi->Release();
    CHECK(created);
    CHECK(app.dcomp->CreateTargetForHwnd(app.window, TRUE, &app.target));
    CHECK(app.dcomp->CreateVisual(&app.bandRoot));
    CHECK(app.dcomp->CreateVisual(&app.bandStrip));
    CHECK(app.dcomp->CreateSurface((UINT)width, (UINT)(2 * height), DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_IGNORE,
        &app.bandSurface));
    ID3D11Texture2D *texture = nullptr;
    POINT offset = {0, 0};
    CHECK(app.bandSurface->BeginDraw(nullptr, __uuidof(ID3D11Texture2D), (void **)&texture, &offset));
    for (int copy = 0; copy < 2; copy++) {
        D3D11_BOX box = {(UINT)offset.x, (UINT)(offset.y + copy * height), 0, (UINT)(offset.x + width),
            (UINT)(offset.y + (copy + 1) * height), 1};
        app.d3dContext->UpdateSubresource(texture, 0, &box, tile, (UINT)width * 4, 0);
    }
    texture->Release();
    CHECK(app.bandSurface->EndDraw());
    DeleteDC(tileContext);
    DeleteObject(tileBitmap);
    CHECK(app.bandStrip->SetContent(app.bandSurface));
    CHECK(app.dcomp->CreateAnimation(&app.bandScroll));
    CHECK(app.bandScroll->AddCubic(0.0, 0.0f, (float)(-height / BandPeriodSeconds), 0.0f, 0.0f));
    CHECK(app.bandScroll->AddRepeat(BandPeriodSeconds, BandPeriodSeconds));
    CHECK(app.bandStrip->SetOffsetY(app.bandScroll));
    CHECK(app.bandRoot->SetOffsetX((float)band.left));
    CHECK(app.bandRoot->SetOffsetY((float)band.top));
    D2D_RECT_F clip = {0.0f, 0.0f, (float)width, (float)height};
    CHECK(app.bandRoot->SetClip(clip));
    CHECK(app.bandRoot->AddVisual(app.bandStrip, FALSE, nullptr));
    CHECK(app.target->SetRoot(app.bandRoot));
    CHECK(app.dcomp->Commit());
    LONG monitorWidth = app.monitor.right - app.monitor.left, monitorHeight = app.monitor.bottom - app.monitor.top;
    app.bandFraction = (double)width * height / ((double)monitorWidth * monitorHeight);
    app.bandFps = (long)app.refreshHz;
    app.bandReady = true;
    return true;
}

// A checksum of what the screen shows in the band's top-left corner, read through the composed desktop.
static uint64_t bandChecksum() {
    const int side = 64;
    HDC screen = GetDC(nullptr);
    HBITMAP bitmap = nullptr;
    uint32_t *bits = nullptr;
    HDC copy = dibContext(side, side, &bitmap, &bits);
    uint64_t sum = 0;
    if (screen && copy) {
        BitBlt(copy, 0, 0, side, side, screen, app.windowRect.left + app.bandRect.left,
            app.windowRect.top + app.bandRect.top, SRCCOPY);
        GdiFlush();
        for (int index = 0; index < side * side; index++) sum = sum * 1099511628211ULL + bits[index];
    }
    if (copy) DeleteDC(copy);
    if (bitmap) DeleteObject(bitmap);
    if (screen) ReleaseDC(nullptr, screen);
    return sum;
}

static void show() { RedrawWindow(app.window, nullptr, nullptr, RDW_INVALIDATE | RDW_UPDATENOW); }

static void paint(HDC dc) {
    RECT client;
    GetClientRect(app.window, &client);
    HBRUSH shade = (HBRUSH)GetStockObject(app.isWhite ? WHITE_BRUSH : BLACK_BRUSH);
    if (app.showsText) {
        BitBlt(dc, 0, 0, client.right, client.bottom, app.images[app.isWhite ? 1 : 0], 0, 0, SRCCOPY);
        FillRect(dc, &app.squareRect, shade);
    } else {
        FillRect(dc, &client, shade);
    }
}

// Flips and paints synchronously, then logs when the event was posted and when its flip was painted.
static void toggle(const char *source) {
    double posted = messageUptime();
    app.isWhite = !app.isWhite;
    app.toggles += 1;
    show();
    double handled = uptimeNow();
    emit("{\"event\":\"toggle\",\"n\":%lu,\"source\":\"%s\",\"white\":%s,\"event_uptime\":%.6f,\"handled_uptime\":%.6f}",
        app.toggles, source, app.isWhite ? "true" : "false", posted, handled);
}

static void rawKey(HRAWINPUT handle) {
    RAWINPUT input;
    UINT size = sizeof input;
    if (GetRawInputData(handle, RID_INPUT, &input, &size, sizeof(RAWINPUTHEADER)) == (UINT)-1) return;
    if (input.header.dwType != RIM_TYPEKEYBOARD) return;
    const RAWKEYBOARD &key = input.data.keyboard;
    bool isF13 = key.VKey == VK_F13 || (key.MakeCode == F13ScanCode && !(key.Flags & (RI_KEY_E0 | RI_KEY_E1)));
    if (!isF13) return;
    if (key.Flags & RI_KEY_BREAK) {
        app.f13Down = false;
        return;
    }
    if (app.f13Down) return;
    app.f13Down = true;
    if (app.toggleOn == ToggleKey) toggle("key");
}

static void mouseDown(LPARAM position) {
    // An activation click moves the cursor too, so the next move away from it must still flip.
    app.lastMove = {GET_X_LPARAM(position), GET_Y_LPARAM(position)};
    if (app.toggleOn == ToggleClick) toggle("click");
    else emit("{\"event\":\"click\",\"event_uptime\":%.6f}", messageUptime());
}

static void mouseMoved(LPARAM position) {
    if (app.toggleOn != ToggleMove) return;
    POINT point = {GET_X_LPARAM(position), GET_Y_LPARAM(position)};
    // Windows also posts WM_MOUSEMOVE when windows appear or change, and a viewer may forward one position twice:
    // neither may flip the square back within a trial.
    if (point.x == app.lastMove.x && point.y == app.lastMove.y) {
        emit("{\"event\":\"move_repeat\",\"event_uptime\":%.6f}", messageUptime());
        return;
    }
    app.lastMove = point;
    toggle("move");
}

static void timer(WPARAM id) {
    switch (id) {
    case TimerReady:
        KillTimer(app.window, TimerReady);
        state("ready");
        if (app.bandReady) {
            app.bandSample = bandChecksum();
            SetTimer(app.window, TimerBand, BandCheckMs, nullptr);
        }
        break;
    case TimerBand:
        KillTimer(app.window, TimerBand);
        emit("{\"event\":\"band\",\"moving\":%s,\"fps\":%ld}", bandChecksum() != app.bandSample ? "true" : "false", app.bandFps);
        break;
    case TimerPrewarm:
        // Shows the inverse once before the first trial, so no trial pays for its first copy.
        app.isWhite = !app.isWhite;
        show();
        if (++app.prewarmSteps >= 2) KillTimer(app.window, TimerPrewarm);
        break;
    case TimerExpire:
        KillTimer(app.window, TimerExpire);
        state("expired");
        DestroyWindow(app.window);
        break;
    }
}

static LRESULT CALLBACK windowProc(HWND window, UINT message, WPARAM wParam, LPARAM lParam) {
    switch (message) {
    case WM_INPUT:
        rawKey((HRAWINPUT)lParam);
        break;
    case WM_LBUTTONDOWN:
        mouseDown(lParam);
        return 0;
    case WM_MOUSEMOVE:
        mouseMoved(lParam);
        return 0;
    case WM_ACTIVATE:
        if (LOWORD(wParam) == WA_INACTIVE) state("resigned_key");
        else state("became_key");
        break;
    case WM_TIMER:
        timer(wParam);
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

static bool parseRect(const wchar_t *value, Unit *unit) {
    int x0, y0, x1, y1;
    wchar_t extra;
    if (swscanf_s(value, L"%d,%d,%d,%d%c", &x0, &y0, &x1, &y1, &extra, 1) != 4) return false;
    if (x0 < 0 || y0 < 0 || x1 > 1000 || y1 > 1000 || x1 <= x0 || y1 <= y0) return false;
    *unit = {x0, y0, x1, y1};
    return true;
}

static bool parseSquare(const wchar_t *value, Square *square) {
    int cx, cy, side;
    wchar_t extra;
    if (swscanf_s(value, L"%d,%d,%d%c", &cx, &cy, &side, &extra, 1) != 3) return false;
    if (cx < 0 || cy < 0 || cx > 1000 || cy > 1000 || side < 1 || side > 1000) return false;
    *square = {cx, cy, side};
    return true;
}

static bool parseToggle(const wchar_t *value, Toggle *toggleOn) {
    if (!wcscmp(value, L"key")) *toggleOn = ToggleKey;
    else if (!wcscmp(value, L"click")) *toggleOn = ToggleClick;
    else if (!wcscmp(value, L"move")) *toggleOn = ToggleMove;
    else return false;
    return true;
}

static bool parsePattern(const wchar_t *value, bool *showsText, bool *busy) {
    if (wcscmp(value, L"solid") && wcscmp(value, L"text") && wcscmp(value, L"busy")) return false;
    *busy = !wcscmp(value, L"busy");
    *showsText = *busy || !wcscmp(value, L"text");
    return true;
}

static bool parseSeconds(const wchar_t *value, double *seconds) {
    wchar_t *end = nullptr;
    double parsed = wcstod(value, &end);
    if (!end || *end || parsed < 5 || parsed > 3600) return false;
    *seconds = parsed;
    return true;
}

// Parses the flags exactly as responder.m does; the log path or nullptr on a usage error.
static const wchar_t *parseArguments(int count, wchar_t **values) {
    const wchar_t *logPath = nullptr;
    if ((count - 1) % 2) return nullptr;
    for (int index = 1; index + 1 < count; index += 2) {
        const wchar_t *flag = values[index], *value = values[index + 1];
        if (!wcscmp(flag, L"--log")) logPath = value;
        else if (!wcscmp(flag, L"--rect") && parseRect(value, &app.unit)) {}
        else if (!wcscmp(flag, L"--toggle") && parseToggle(value, &app.toggleOn)) {}
        else if (!wcscmp(flag, L"--pattern") && parsePattern(value, &app.showsText, &app.busy)) {}
        else if (!wcscmp(flag, L"--band") && parseRect(value, &app.unitBand)) {}
        else if (!wcscmp(flag, L"--square") && parseSquare(value, &app.square)) {}
        else if (!wcscmp(flag, L"--seconds") && parseSeconds(value, &app.seconds)) {}
        else return nullptr;
    }
    return logPath;
}

// The primary monitor (the one the Windows host captures): its rectangle in physical pixels, refresh rate and DPI.
static void readMonitor() {
    const POINT origin = {0, 0};
    HMONITOR monitor = MonitorFromPoint(origin, MONITOR_DEFAULTTOPRIMARY);
    MONITORINFOEXW info = {};
    info.cbSize = sizeof info;
    GetMonitorInfoW(monitor, &info);
    app.monitor = info.rcMonitor;
    DEVMODEW mode = {};
    mode.dmSize = sizeof mode;
    app.refreshHz = EnumDisplaySettingsW(info.szDevice, ENUM_CURRENT_SETTINGS, &mode) ? mode.dmDisplayFrequency : 0;
    UINT dpiX = 96, dpiY = 96;
    if (FAILED(GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &dpiX, &dpiY))) dpiX = 96;
    app.dpi = dpiX;
}

static bool createWindow(HINSTANCE instance) {
    WNDCLASSEXW windowClass = {};
    windowClass.cbSize = sizeof windowClass;
    windowClass.lpfnWndProc = windowProc;
    windowClass.hInstance = instance;
    windowClass.hCursor = LoadCursor(nullptr, IDC_ARROW);
    windowClass.lpszClassName = L"RDXLatencyResponder";
    if (!RegisterClassExW(&windowClass)) return false;
    app.windowRect = unitRect(app.unit);
    app.window = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, windowClass.lpszClassName, L"RDX Latency Responder",
        WS_POPUP, app.windowRect.left, app.windowRect.top, app.windowRect.right - app.windowRect.left,
        app.windowRect.bottom - app.windowRect.top, nullptr, nullptr, instance, nullptr);
    if (!app.window) return false;
    RAWINPUTDEVICE keyboard = {0x01, 0x06, RIDEV_INPUTSINK, app.window};
    return RegisterRawInputDevices(&keyboard, 1, sizeof keyboard) != FALSE;
}

static int fail(const char *message) {
    fputs(message, stderr);
    return 2;
}

static int run(HINSTANCE instance) {
    readMonitor();
    if (!createWindow(instance)) return fail("the responder window could not be created\n");
    int width = app.windowRect.right - app.windowRect.left, height = app.windowRect.bottom - app.windowRect.top;
    if (app.showsText && (!placeSquare() || !prepareText(width, height))) {
        return fail("the text pattern needs its square inside the window\n");
    }
    if (app.busy && !addBand()) return fail("the busy band must lie inside the window and clear of the square\n");
    ShowWindow(app.window, SW_SHOW);
    SetForegroundWindow(app.window);
    show();
    if (app.showsText) SetTimer(app.window, TimerPrewarm, PrewarmStepMs, nullptr);
    SetTimer(app.window, TimerReady, ReadyDelayMs, nullptr);
    SetTimer(app.window, TimerExpire, (UINT)(app.seconds * 1000), nullptr);
    MSG message;
    while (GetMessageW(&message, nullptr, 0, 0) > 0) {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    return 0;
}

int WINAPI wWinMain(HINSTANCE instance, HINSTANCE previous, PWSTR commandLine, int show) {
    (void)previous;
    (void)commandLine;
    (void)show;
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    app.unit = {300, 300, 700, 700};
    app.unitBand = {580, 0, 1000, 1000};
    app.square = {500, 500, 120};
    app.seconds = 600;
    app.toggleOn = ToggleKey;
    app.lastMove = {-1, -1};
    int count = 0;
    wchar_t **values = CommandLineToArgvW(GetCommandLineW(), &count);
    const wchar_t *logPath = values ? parseArguments(count, values) : nullptr;
    if (!logPath) return fail(usage);
    // The driver reads the log while the responder runs (cmd's type, which does not share write access), and
    // _wfopen_s opens a file unshared, so open it with sharing explicitly.
    app.log = _wfsopen(logPath, L"a", _SH_DENYNO);
    if (!app.log) return 2;
    LocalFree(values);
    SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    int code = run(instance);
    SetThreadExecutionState(ES_CONTINUOUS);
    fclose(app.log);
    return code;
}
