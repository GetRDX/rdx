// One application's window in place of the desktop on a Windows host (the app-stream design;
// docs/direct.md §21.16): the reads and moves of top-level windows that src/app_window/win.rs wraps.
// The rules that decide what they mean are in src/app_window.rs. Nothing here waits on another
// process: titles are read without a message (GetWindowTextW does not send WM_GETTEXT to another
// process's window), a move is posted (SWP_ASYNCWINDOWPOS), and no call sends a message that a hung
// application could hold. Nothing here logs a name, a path or a title.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <dwmapi.h>
#include <algorithm>
#include <cstdint>
#include <cstring>
#include <cwchar>
#include <mutex>
#include <string>
#include <vector>

namespace {
// The most top-level windows one walk visits, so a z-order that changes under it cannot keep it going.
constexpr uint32_t kMaxWalk = 4096;
// How far a chain of owners is followed.
constexpr uint32_t kMaxOwners = 16;
// Bounded table of known (HWND, thread) target pairs so activate/move verify HWND thread
// ownership without changing their C FFI signatures.
constexpr size_t kMaxTrackedTargets = 64;
constexpr ULONGLONG kPinnedTargetGraceMs = 5000;
constexpr uint32_t kFlagMinimized = 1u << 1;
constexpr uint32_t kReadOnScreen = 1u << 0;
constexpr uint32_t kReadResizable = 1u << 1;

// rdx_app_top_window, `NativeTopWindow` in win.rs.
struct TopWindow {
    uint64_t handle;
    uint32_t process;
    uint32_t thread;
    uint32_t flags;
    int32_t left, top, right, bottom;
    uint32_t dpi;
    uint16_t file_name[260];
    uint16_t description[128];
};
static_assert(sizeof(TopWindow) == 816, "matches NativeTopWindow");

// `NativeRead` in win.rs.
struct WindowRead {
    uint32_t flags;
    int32_t left, top, right, bottom;
    uint32_t dpi;
    uint16_t title[256];
};
static_assert(sizeof(WindowRead) == 536, "matches NativeRead");

HWND window_of(uint64_t handle) { return reinterpret_cast<HWND>(static_cast<uintptr_t>(handle)); }

bool is_cloaked(HWND window) {
    DWORD cloaked = 0;
    return SUCCEEDED(DwmGetWindowAttribute(window, DWMWA_CLOAKED, &cloaked, sizeof(cloaked))) && cloaked != 0;
}

// The frame as it is drawn, without the invisible resize borders, else the window's rectangle.
bool frame_of(HWND window, RECT& frame) {
    if (SUCCEEDED(DwmGetWindowAttribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, &frame, sizeof(frame)))) return true;
    return GetWindowRect(window, &frame) != 0;
}

bool has_class(HWND window, const wchar_t* name) {
    wchar_t class_name[64]{};
    return GetClassNameW(window, class_name, 64) > 0 && std::wcscmp(class_name, name) == 0;
}

// The shell's desktop and taskbars: never an application's window.
bool is_shell(HWND window) {
    for (const wchar_t* name : {L"Progman", L"WorkerW", L"Shell_TrayWnd", L"Shell_SecondaryTrayWnd"}) {
        if (has_class(window, name)) return true;
    }
    return false;
}

// A window the taskbar would show, minimised ones included.
bool is_normal(HWND window) {
    if (!IsWindowVisible(window) || is_cloaked(window) || is_shell(window)) return false;
    const LONG_PTR extended = GetWindowLongPtrW(window, GWL_EXSTYLE);
    const bool asks = (extended & WS_EX_APPWINDOW) != 0;
    const bool is_unowned = GetWindow(window, GW_OWNER) == nullptr && (extended & WS_EX_TOOLWINDOW) == 0;
    return (asks || is_unowned) && (extended & WS_EX_NOACTIVATE) == 0 && GetWindowTextLengthW(window) > 0;
}

// The process of the application `window` shows: a Store app's frame window is hosted by another
// process than the app's, whose own window is its child.
DWORD app_process(HWND window, DWORD own) {
    if (!has_class(window, L"ApplicationFrameWindow")) return own;
    HWND core = FindWindowExW(window, nullptr, L"Windows.UI.Core.CoreWindow", nullptr);
    DWORD process = 0;
    if (core && GetWindowThreadProcessId(core, &process) && process) return process;
    return own;
}

std::wstring program_of(DWORD process) {
    HANDLE opened = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, process);
    if (!opened) return {};
    wchar_t path[MAX_PATH * 2]{};
    DWORD length = MAX_PATH * 2;
    const BOOL read = QueryFullProcessImageNameW(opened, 0, path, &length);
    CloseHandle(opened);
    return read ? std::wstring(path, length) : std::wstring();
}

// What the program's version resource calls it, in its first language; empty when it says nothing.
std::wstring description_of(const std::wstring& path) {
    DWORD ignored = 0;
    const DWORD size = GetFileVersionInfoSizeW(path.c_str(), &ignored);
    if (size == 0) return {};
    std::vector<uint8_t> data(size);
    if (!GetFileVersionInfoW(path.c_str(), 0, size, data.data())) return {};
    struct Translation {
        WORD language, code_page;
    }* translation = nullptr;
    UINT length = 0;
    if (!VerQueryValueW(data.data(), L"\\VarFileInfo\\Translation", reinterpret_cast<void**>(&translation),
                        &length) ||
        length < sizeof(Translation)) {
        return {};
    }
    wchar_t key[64]{};
    swprintf(key, 64, L"\\StringFileInfo\\%04x%04x\\FileDescription", translation->language,
             translation->code_page);
    wchar_t* text = nullptr;
    if (!VerQueryValueW(data.data(), key, reinterpret_cast<void**>(&text), &length) || !text || length == 0) {
        return {};
    }
    return std::wstring(text, wcsnlen(text, length));
}

// `text` into `out` of `capacity` units, cut and NUL-terminated.
void copy_text(const std::wstring& text, uint16_t* out, size_t capacity) {
    const size_t length = std::min(text.size(), capacity - 1);
    for (size_t index = 0; index < length; ++index) out[index] = static_cast<uint16_t>(text[index]);
    out[length] = 0;
}

std::wstring file_name_of(const std::wstring& path) {
    const size_t slash = path.find_last_of(L'\\');
    return slash == std::wstring::npos ? path : path.substr(slash + 1);
}

// Verifies that `target` is still a live window belonging to `thread` (never recycled to
// another thread/app) and optionally returns its owning process id.
bool target_matches(HWND target, DWORD thread, DWORD* target_process = nullptr) {
    if (!target || thread == 0 || !IsWindow(target)) return false;
    DWORD process = 0;
    const DWORD actual_thread = GetWindowThreadProcessId(target, &process);
    if (actual_thread == 0 || actual_thread != thread || process == 0) return false;
    if (target_process) *target_process = process;
    return true;
}

struct TrackedTarget {
    uint64_t handle;
    uint32_t thread;
    bool pinned;
    ULONGLONG seen_ms;
};

std::mutex& target_table_mutex() {
    static std::mutex mutex;
    return mutex;
}

std::vector<TrackedTarget>& target_table() {
    static std::vector<TrackedTarget> entries;
    return entries;
}

// Records the expected creator thread for `handle`. Calls from `read`/`hit`/`front` (`pinned =
// true`) carry the active session's expected thread and cannot be overwritten by concurrent
// `list` scans while recently active.
void remember_target_thread(uint64_t handle, uint32_t thread, bool pinned) {
    if (handle == 0 || thread == 0) return;
    const ULONGLONG now = GetTickCount64();
    std::lock_guard<std::mutex> guard(target_table_mutex());
    auto& entries = target_table();
    for (auto& entry : entries) {
        if (entry.handle == handle) {
            if (!pinned && entry.pinned && (now - entry.seen_ms) < kPinnedTargetGraceMs) {
                return;
            }
            entry.thread = thread;
            entry.pinned = pinned;
            entry.seen_ms = now;
            return;
        }
    }
    if (entries.size() >= kMaxTrackedTargets) {
        entries.erase(entries.begin());
    }
    entries.push_back(TrackedTarget{handle, thread, pinned, now});
}

bool lookup_expected_thread(uint64_t handle, uint32_t& thread) {
    if (handle == 0) return false;
    std::lock_guard<std::mutex> guard(target_table_mutex());
    for (const auto& entry : target_table()) {
        if (entry.handle == handle) {
            thread = entry.thread;
            return thread != 0;
        }
    }
    return false;
}

// Whether `window` is the target, one it owns of its own application's process, or a popup of its
// thread (a menu, a tooltip, a list that drops down, their shadows). A window another process shows
// for it, such as a credential prompt, is another application's, as on a Mac.
// Rejects everything (including orphan WS_POPUP windows on `thread`) once `target` closes or its
// HWND is recycled to another thread.
bool is_targets(HWND window, HWND target, DWORD thread) {
    DWORD target_process = 0;
    if (!target_matches(target, thread, &target_process)) return false;
    if (!window || !IsWindow(window)) return false;
    DWORD process = 0;
    const DWORD window_thread = GetWindowThreadProcessId(window, &process);
    if (window_thread == 0 || process == 0) return false;
    const bool is_own_process = process == target_process || process == app_process(target, target_process);
    HWND owner = window;
    for (uint32_t depth = 0; is_own_process && owner && depth < kMaxOwners; ++depth) {
        if (owner == target) return true;
        owner = GetWindow(owner, GW_OWNER);
    }
    const LONG_PTR style = GetWindowLongPtrW(window, GWL_STYLE);
    const LONG_PTR extended = GetWindowLongPtrW(window, GWL_EXSTYLE);
    return is_own_process && window_thread == thread && (style & WS_POPUP) != 0 &&
           (extended & WS_EX_APPWINDOW) == 0;
}

void put_rect(const RECT& rect, int32_t& left, int32_t& top, int32_t& right, int32_t& bottom) {
    left = rect.left;
    top = rect.top;
    right = rect.right;
    bottom = rect.bottom;
}

struct Described {
    std::wstring path, description;
};

void fill_top_window(HWND window, TopWindow& entry, std::vector<Described>& described, bool describe) {
    DWORD own = 0;
    entry = TopWindow{};
    entry.handle = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(window));
    entry.thread = GetWindowThreadProcessId(window, &own);
    entry.process = app_process(window, own);
    entry.flags = IsIconic(window) ? kFlagMinimized : 0;
    RECT frame{};
    if (frame_of(window, frame)) put_rect(frame, entry.left, entry.top, entry.right, entry.bottom);
    entry.dpi = GetDpiForWindow(window);
    const std::wstring path = program_of(entry.process);
    copy_text(file_name_of(path), entry.file_name, 260);
    if (!describe || path.empty()) return;
    auto known = std::find_if(described.begin(), described.end(), [&](const Described& one) { return one.path == path; });
    if (known == described.end()) known = described.insert(described.end(), Described{path, description_of(path)});
    copy_text(known->description, entry.description, 128);
}
}  // namespace

// The windows the taskbar would show, front first, at most `capacity` of them; how many it wrote.
// `describe` also reads each program's description, from the disk: never on a thread that must answer
// at once.
extern "C" uint32_t rdx_app_window_list(TopWindow* out, uint32_t capacity, int32_t describe) {
    if (!out) return 0;
    std::vector<Described> described;
    uint32_t count = 0;
    HWND window = GetTopWindow(nullptr);
    for (uint32_t step = 0; window && step < kMaxWalk && count < capacity; ++step) {
        if (is_normal(window)) {
            fill_top_window(window, out[count], described, describe != 0);
            remember_target_thread(out[count].handle, out[count].thread, false);
            ++count;
        }
        window = GetWindow(window, GW_HWNDNEXT);
    }
    return count;
}

// The window now: 1 when read, 0 when it is gone (no such window, or one of another thread now holds
// its handle), -1 when it could not be read.
extern "C" int32_t rdx_app_window_read(uint64_t handle, uint32_t thread, WindowRead* out) {
    if (!out) return -1;
    remember_target_thread(handle, thread, true);
    HWND window = window_of(handle);
    if (!target_matches(window, thread)) return 0;
    *out = WindowRead{};
    RECT frame{};
    if (!frame_of(window, frame)) return -1;
    put_rect(frame, out->left, out->top, out->right, out->bottom);
    const bool is_on_screen = IsWindowVisible(window) && !IsIconic(window) && !is_cloaked(window);
    const LONG_PTR style = GetWindowLongPtrW(window, GWL_STYLE);
    const bool is_resizable = (style & WS_THICKFRAME) != 0 && !IsZoomed(window) && !IsIconic(window);
    out->flags = (is_on_screen ? kReadOnScreen : 0) | (is_resizable ? kReadResizable : 0);
    out->dpi = GetDpiForWindow(window);
    wchar_t title[256]{};
    const int length = GetWindowTextW(window, title, 256);
    copy_text(std::wstring(title, std::max(length, 0)), out->title, 256);
    return 1;
}

// The work area of the monitor that `output` is: 1 when read, else 0.
extern "C" int32_t rdx_app_work_area(int32_t left, int32_t top, int32_t right, int32_t bottom, int32_t* work) {
    if (!work) return 0;
    const RECT output{left, top, right, bottom};
    HMONITOR monitor = MonitorFromRect(&output, MONITOR_DEFAULTTONULL);
    MONITORINFO info{};
    info.cbSize = sizeof(info);
    if (!monitor || !GetMonitorInfoW(monitor, &info)) return 0;
    put_rect(info.rcWork, work[0], work[1], work[2], work[3]);
    return 1;
}

// The device name of the monitor that holds most of the window: 1 when read, else 0.
extern "C" int32_t rdx_app_window_monitor(uint64_t handle, uint16_t* device) {
    if (!device) return 0;
    HMONITOR monitor = MonitorFromWindow(window_of(handle), MONITOR_DEFAULTTONULL);
    MONITORINFOEXW info{};
    info.cbSize = sizeof(info);
    if (!monitor || !GetMonitorInfoW(monitor, &info)) return 0;
    copy_text(std::wstring(info.szDevice, wcsnlen(info.szDevice, CCHDEVICENAME)), device, 32);
    return 1;
}

// What takes a pointer event at x, y (desktop pixels): 1 the target itself, 2 one of its own that is
// a window by itself (a menu, a popup, a dialog), 0 another window, -1 when the system names none.
extern "C" int32_t rdx_app_window_hit(uint64_t handle, uint32_t thread, int32_t x, int32_t y) {
    remember_target_thread(handle, thread, true);
    HWND target = window_of(handle);
    if (!target_matches(target, thread)) return 0;
    HWND window = WindowFromPoint(POINT{x, y});
    HWND root = window ? GetAncestor(window, GA_ROOT) : nullptr;
    if (!root) return -1;
    if (root == target) return 1;
    return is_targets(root, target, thread) ? 2 : 0;
}

// Which window is in front: 1 the target itself, 2 one of its own that is a window by itself (a menu,
// a popup, a dialog), 0 another or none.
extern "C" int32_t rdx_app_window_front(uint64_t handle, uint32_t thread) {
    remember_target_thread(handle, thread, true);
    HWND target = window_of(handle);
    if (!target_matches(target, thread)) return 0;
    HWND front = GetForegroundWindow();
    if (!front) return 0;
    if (front == target) return 1;
    return is_targets(front, target, thread) ? 2 : 0;
}

// Restores the window when it is minimised and asks for it to come to the front. Windows may refuse
// the foreground; the caller checks with rdx_app_window_front.
extern "C" void rdx_app_window_activate(uint64_t handle) {
    uint32_t thread = 0;
    HWND window = window_of(handle);
    if (!lookup_expected_thread(handle, thread) || !target_matches(window, thread)) return;
    if (IsIconic(window)) ShowWindowAsync(window, SW_RESTORE);
    SetForegroundWindow(window);
}

// Asks the window to take the frame left, top, right, bottom (as drawn, desktop pixels), posted so a
// hung application cannot hold the caller: 1 asked, 0 refused (minimised, maximised or of a fixed
// size), -1 when it could not be asked.
extern "C" int32_t rdx_app_window_move(uint64_t handle, int32_t left, int32_t top, int32_t right, int32_t bottom) {
    uint32_t thread = 0;
    HWND window = window_of(handle);
    if (!lookup_expected_thread(handle, thread) || !target_matches(window, thread)) return -1;
    if (IsIconic(window) || IsZoomed(window) || (GetWindowLongPtrW(window, GWL_STYLE) & WS_THICKFRAME) == 0) return 0;
    RECT drawn{}, whole{};
    if (!frame_of(window, drawn) || !GetWindowRect(window, &whole)) return -1;
    // The invisible borders around the drawn frame, which SetWindowPos counts.
    const LONG margin_left = drawn.left - whole.left, margin_top = drawn.top - whole.top;
    const LONG margin_right = whole.right - drawn.right, margin_bottom = whole.bottom - drawn.bottom;
    const UINT flags = SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    return SetWindowPos(window, nullptr, left - margin_left, top - margin_top,
                        (right - left) + margin_left + margin_right, (bottom - top) + margin_top + margin_bottom,
                        flags)
               ? 1
               : -1;
}

// A handle that says when the process ends; nullptr when it cannot be opened.
extern "C" void* rdx_app_process_open(uint32_t process) {
    return OpenProcess(SYNCHRONIZE, FALSE, process);
}

// 1 once the process has ended, 0 while it runs, -1 when it cannot be told.
extern "C" int32_t rdx_app_process_exited(void* process) {
    if (!process) return -1;
    const DWORD waited = WaitForSingleObject(static_cast<HANDLE>(process), 0);
    if (waited == WAIT_OBJECT_0) return 1;
    return waited == WAIT_TIMEOUT ? 0 : -1;
}

extern "C" void rdx_app_process_close(void* process) {
    if (process) CloseHandle(static_cast<HANDLE>(process));
}

namespace {
struct IconParts {
    HICON icon = nullptr;
    ICONINFO info{};
    ~IconParts() {
        if (info.hbmMask) DeleteObject(info.hbmMask);
        if (info.hbmColor) DeleteObject(info.hbmColor);
        if (icon) DestroyIcon(icon);
    }
};

// The 32-bit top-down rows of `bitmap`, `edge` pixels square.
bool rows_of(HBITMAP bitmap, uint32_t edge, uint8_t* out) {
    HDC dc = GetDC(nullptr);
    if (!dc) return false;
    BITMAPINFO info{};
    info.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    info.bmiHeader.biWidth = static_cast<LONG>(edge);
    info.bmiHeader.biHeight = -static_cast<LONG>(edge);
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB;
    const int read = GetDIBits(dc, bitmap, 0, edge, out, &info, DIB_RGB_COLORS);
    ReleaseDC(nullptr, dc);
    return read == static_cast<int>(edge);
}
}  // namespace

// The icon of the process's program at `edge` pixels square, as straight-alpha BGRA rows into `bgra`
// of `length` bytes: 1 when drawn, 0 when it has none. An icon without alpha takes it from its mask.
// It reads the disk: never on a thread that must answer at once.
extern "C" int32_t rdx_app_icon(uint32_t process, uint32_t edge, uint8_t* bgra, uint32_t length) {
    if (!bgra || edge == 0 || edge > 256 || length != edge * edge * 4) return 0;
    const std::wstring path = program_of(process);
    if (path.empty()) return 0;
    IconParts parts;
    // 0 when the program has no icon, 0xFFFFFFFF when its file cannot be read.
    const UINT extracted = PrivateExtractIconsW(path.c_str(), 0, static_cast<int>(edge), static_cast<int>(edge),
                                                &parts.icon, nullptr, 1, LR_DEFAULTCOLOR);
    if (extracted == 0 || extracted == 0xFFFFFFFFu || !parts.icon || !GetIconInfo(parts.icon, &parts.info) ||
        !parts.info.hbmColor) {
        return 0;
    }
    BITMAP bitmap{};
    if (!GetObjectW(parts.info.hbmColor, sizeof(bitmap), &bitmap) || bitmap.bmWidth != static_cast<LONG>(edge) ||
        bitmap.bmHeight != static_cast<LONG>(edge) || !rows_of(parts.info.hbmColor, edge, bgra)) {
        return 0;
    }
    bool has_alpha = false;
    for (uint32_t index = 3; index < length && !has_alpha; index += 4) has_alpha = bgra[index] != 0;
    if (has_alpha || !parts.info.hbmMask) return 1;
    std::vector<uint8_t> mask(length);
    if (!rows_of(parts.info.hbmMask, edge, mask.data())) return 1;
    // The mask is white where the icon is transparent.
    for (uint32_t index = 0; index < length; index += 4) bgra[index + 3] = mask[index] ? 0 : 255;
    return 1;
}
