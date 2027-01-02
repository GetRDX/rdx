#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <algorithm>
#include <windows.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <shellscalingapi.h>
#include <wtsapi32.h>
#include <wrl/client.h>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <memory>
#include <new>
#include <utility>
#include <vector>

using Microsoft::WRL::ComPtr;

// Direct media encoder (direct_encoder.cpp).
#include "direct_encoder.h"

// Pointer painter (cursor.cpp): draws the duplication's pointer shape into a texture.
extern "C" void* rdx_pointer_painter_create(void* device);
extern "C" int rdx_pointer_painter_set_shape(void* painter, uint32_t kind, uint32_t width, uint32_t height,
                                             uint32_t pitch, const uint8_t* bits, size_t length);
extern "C" int rdx_pointer_painter_draw(void* painter, void* target, int32_t x, int32_t y);
extern "C" void rdx_pointer_painter_destroy(void* painter);

namespace {
constexpr uint32_t kMaxDimension = 8192;
constexpr uint64_t kMaxPixels = 16ull * 1024 * 1024;
constexpr uint8_t kMaxGdiFailures = 3;
constexpr uint32_t kMaxShapeBytes = 1u << 20;

enum class CaptureMode { AwaitFirstDxgi, Dxgi, Gdi };

struct GdiSnapshot {
    HDC screen = nullptr;
    HDC memory = nullptr;
    HBITMAP bitmap = nullptr;
    HGDIOBJ original = nullptr;
    uint8_t* bits = nullptr;
    std::unique_ptr<uint8_t[]> previous;
    bool has_previous = false;
    // A look saw a change that Desktop Duplication had not reported by then. That alone proves
    // nothing: the look can come between duplication's last answer and its report of the same
    // change. Every frame duplication reports ends this snapshot, so a change still unreported
    // at the next look, 250 ms on, is one that duplication missed.
    bool has_unreported_change = false;

    ~GdiSnapshot() {
        if (original) SelectObject(memory, original);
        if (bitmap) DeleteObject(bitmap);
        if (memory) DeleteDC(memory);
        if (screen) ReleaseDC(nullptr, screen);
    }

    bool open(uint32_t width, uint32_t height, size_t length) {
        screen = GetDC(nullptr);
        if (!screen) return false;
        memory = CreateCompatibleDC(screen);
        if (!memory) return false;
        BITMAPINFO info{};
        info.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
        info.bmiHeader.biWidth = static_cast<LONG>(width);
        info.bmiHeader.biHeight = -static_cast<LONG>(height);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        void* dib_bits = nullptr;
        bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &dib_bits, nullptr, 0);
        if (!bitmap || !dib_bits) return false;
        original = SelectObject(memory, bitmap);
        if (!original || original == HGDI_ERROR) {
            original = nullptr;
            return false;
        }
        bits = static_cast<uint8_t*>(dib_bits);
        previous.reset(new (std::nothrow) uint8_t[length]);
        return previous != nullptr;
    }
};

// The system's key for an output: its adapter's LUID and its device name (`OutputKey` in
// outputs.rs). Kept in memory only.
struct OutputKey {
    uint32_t adapter_low;
    int32_t adapter_high;
    wchar_t device_name[32];
};
static_assert(sizeof(OutputKey) == 72, "OutputKey is outputs.rs's layout");

// One output attached to the desktop, as `rdx_capture_outputs` describes it
// (`OutputDescription` in outputs.rs).
struct OutputDescription {
    OutputKey key;
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
    uint32_t rotation;
    uint32_t refresh_hz;
    uint32_t dpi;
    uint32_t flags;
};
static_assert(sizeof(OutputDescription) == 104, "OutputDescription is outputs.rs's layout");

constexpr uint32_t kOutputPrimary = 1u << 0;
constexpr uint32_t kOutputBuiltIn = 1u << 1;
constexpr uint32_t kOutputMirrored = 1u << 2;

struct PainterDeleter {
    void operator()(void* painter) const { rdx_pointer_painter_destroy(painter); }
};

// The pointer shape duplication last reported, kept so it can be drawn again on a new device.
struct PointerShape {
    uint32_t kind = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t pitch = 0;
    std::vector<uint8_t> bits;
};

struct Capture {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<IDXGIOutputDuplication> duplication;
    ComPtr<IDXGIOutput1> output;
    ComPtr<ID3D11Texture2D> staging;
    // The newest duplication frame, copied on the GPU so the frame is released at once. It
    // feeds the Direct media encoder and the CPU staging copy for WebRTC.
    ComPtr<ID3D11Texture2D> latest;
    // Clean encoder shared slot holding the newest committed frame when `capture.latest` was
    // skipped on the Direct-only fast path (`latest_stale == true`). Refcounted via ComPtr so
    // `refresh_latest` never depends on the encoder's lifetime.
    ComPtr<ID3D11Texture2D> latest_slot;
    ComPtr<IDXGIKeyedMutex> latest_slot_mutex;
    int64_t latest_us = 0;
    // When the duplication was last recreated, on the host clock: a frame of it shows the
    // desktop as it was then at the earliest, and is never stamped earlier, so the picture of
    // a new duplication is told from the one before it by its time alone.
    int64_t floor_us = 0;
    int64_t pointer_us = 0;
    bool has_latest = false;
    bool latest_stale = false;
    void* fed_encoder = nullptr;
    // Reusable buffer for DXGI GetFrameDirtyRects metadata forwarded to NVENC qpDeltaMap ROI.
    std::vector<RECT> dirty_rects;
    std::unique_ptr<void, PainterDeleter> painter;
    PointerShape shape;
    int32_t pointer_x = 0;
    int32_t pointer_y = 0;
    bool pointer_visible = false;
    // Whether the last picture given to the encoder had the pointer drawn in.
    bool drawing = false;
    // The pointer moved, changed or went (or drawing was switched) since the encoder's picture.
    bool pointer_pending = false;
    std::chrono::steady_clock::time_point last_submit{};
    // Frames redrawn only because the pointer moved follow Direct media's capture rate: one frame
    // at that rate (rdx_capture_next_direct sets it).
    std::chrono::microseconds pointer_interval{16'667};
    HMONITOR monitor = nullptr;
    RECT bounds{};
    uint32_t width = 0;
    uint32_t height = 0;
    // The output was selected (a session that switches displays): capture keeps it while it is
    // attached, unrotated and of the same rectangle, also when another monitor becomes the
    // primary. Otherwise capture follows the primary.
    bool is_pinned = false;
    // The output's key, valid while `output` is set.
    OutputKey key{};
    CaptureMode mode = CaptureMode::AwaitFirstDxgi;
    std::unique_ptr<GdiSnapshot> gdi;
    std::chrono::steady_clock::time_point last_dxgi_frame{};
    std::chrono::steady_clock::time_point next_gdi_probe{};
    uint8_t gdi_failures = 0;
    bool has_frame = false;
    // The last frame delivered went to the Direct encoder, with one set: a duplication frame,
    // or a GDI look's picture while the duplication has delivered none yet. Any other GDI
    // frame does not, so the encoder may still hold an older picture, perhaps another output's.
    bool is_fed = false;
};

struct PublicIdentity {
    uint32_t session_id;
    uintptr_t monitor;
    wchar_t output_name[32];
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
};

bool desktop_ready(DWORD* session_out = nullptr) {
    DWORD current_session = 0;
    if (!ProcessIdToSessionId(GetCurrentProcessId(), &current_session) || current_session == 0) return false;
    LPWSTR state_bytes = nullptr;
    DWORD state_length = 0;
    if (!WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, current_session, WTSConnectState,
                                     &state_bytes, &state_length)) return false;
    const bool active = state_length >= sizeof(WTS_CONNECTSTATE_CLASS) &&
                        *reinterpret_cast<WTS_CONNECTSTATE_CLASS*>(state_bytes) == WTSActive;
    WTSFreeMemory(state_bytes);
    if (!active) return false;
    HDESK desktop = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
    if (!desktop) return false;
    wchar_t name[64]{};
    DWORD length = 0;
    const bool ready = GetUserObjectInformationW(desktop, UOI_NAME, name, sizeof(name), &length) &&
                       wcscmp(name, L"Default") == 0;
    CloseDesktop(desktop);
    if (ready && session_out) *session_out = current_session;
    return ready;
}

bool same_display(const Capture& capture) {
    MONITORINFO info{};
    info.cbSize = sizeof(info);
    DXGI_OUTPUT_DESC output{};
    return SUCCEEDED(capture.output->GetDesc(&output)) && output.AttachedToDesktop &&
           output.Rotation == DXGI_MODE_ROTATION_IDENTITY &&
           output.Monitor == capture.monitor && EqualRect(&output.DesktopCoordinates, &capture.bounds) &&
           GetMonitorInfoW(capture.monitor, &info) &&
           (capture.is_pinned || (info.dwFlags & MONITORINFOF_PRIMARY) != 0) &&
           EqualRect(&info.rcMonitor, &capture.bounds);
}

bool public_desktop_ready(DWORD* session_out = nullptr) {
    DWORD session = 0;
    if (!desktop_ready(&session)) return false;
    wchar_t name[64]{};
    DWORD length = 0;
    const HDESK thread_desktop = GetThreadDesktop(GetCurrentThreadId());
    if (!thread_desktop ||
        !GetUserObjectInformationW(thread_desktop, UOI_NAME, name, sizeof(name), &length) ||
        wcscmp(name, L"Default") != 0) return false;
    const HWINSTA station = GetProcessWindowStation();
    const bool ready = station && GetUserObjectInformationW(station, UOI_NAME, name, sizeof(name), &length) &&
                       wcscmp(name, L"WinSta0") == 0;
    if (ready && session_out) *session_out = session;
    return ready;
}

struct PrimaryMonitor {
    HMONITOR monitor = nullptr;
    MONITORINFOEXW info{};
};

BOOL CALLBACK find_primary_monitor(HMONITOR monitor, HDC, LPRECT, LPARAM data) {
    auto& primary = *reinterpret_cast<PrimaryMonitor*>(data);
    MONITORINFOEXW info{};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, reinterpret_cast<LPMONITORINFO>(&info))) return FALSE;
    if (!(info.dwFlags & MONITORINFOF_PRIMARY)) return TRUE;
    primary.monitor = monitor;
    primary.info = info;
    return FALSE;
}

// The identity of `monitor` on the shared desktop: this session, the monitor, its device name
// and its rectangle now. Synchronously checks desktop readiness once after reading monitor info
// so the check is fresh with no redundant double-syscall.
bool monitor_identity(HMONITOR monitor, PublicIdentity& identity) {
    if (!monitor) return false;
    MONITORINFOEXW info{};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, reinterpret_cast<LPMONITORINFO>(&info)) || !info.szDevice[0]) return false;
    if (info.rcMonitor.right <= info.rcMonitor.left || info.rcMonitor.bottom <= info.rcMonitor.top) return false;
    DWORD session = 0;
    if (!public_desktop_ready(&session)) return false;
    PublicIdentity current{};
    current.session_id = session;
    current.monitor = reinterpret_cast<uintptr_t>(monitor);
    std::memcpy(current.output_name, info.szDevice, sizeof(current.output_name));
    current.left = info.rcMonitor.left;
    current.top = info.rcMonitor.top;
    current.right = info.rcMonitor.right;
    current.bottom = info.rcMonitor.bottom;
    identity = current;
    return true;
}

bool current_public_identity(PublicIdentity& identity) {
    PrimaryMonitor primary;
    if (!EnumDisplayMonitors(nullptr, nullptr, find_primary_monitor,
                             reinterpret_cast<LPARAM>(&primary)) && !primary.monitor) return false;
    return monitor_identity(primary.monitor, identity);
}

// Whether `expected` still names the shared desktop's monitor it was made for, unchanged: the
// session, the monitor, its device name and its rectangle all match what they are now.
bool public_identity_matches(const PublicIdentity* expected) {
    PublicIdentity current{};
    return expected && monitor_identity(reinterpret_cast<HMONITOR>(expected->monitor), current) &&
           expected->session_id == current.session_id &&
           expected->monitor == current.monitor &&
           std::memcmp(expected->output_name, current.output_name, sizeof(current.output_name)) == 0 &&
           expected->left == current.left && expected->top == current.top &&
           expected->right == current.right && expected->bottom == current.bottom;
}

// 3 means Windows refused the event (for example UIPI with an elevated window in the
// foreground) while this desktop is still the one being shared; nothing was inserted.
constexpr int kPublicRefused = 3;

// The mark on the mouse input a host injects for a viewer (dwExtraInfo), by which the host's
// viewing notice lets a viewer's pointer through it (crates/rdx-host/src/windows_notice.rs,
// VIEWER_INPUT): the viewer does not see the notice.
constexpr ULONG_PTR kRdxViewerInput = 0x52445849;

int send_public(const PublicIdentity* identity, INPUT& input) {
    if (!public_identity_matches(identity)) return 0;
    if (input.type == INPUT_MOUSE) input.mi.dwExtraInfo = kRdxViewerInput;
    if (SendInput(1, &input, sizeof(INPUT)) != 1) {
        return public_identity_matches(identity) ? kPublicRefused : 0;
    }
    return public_identity_matches(identity) ? 1 : 2;
}

int next_gdi(Capture& capture, uint8_t* pixels, size_t length) {
    if (!desktop_ready() || !same_display(capture)) return 2;
    GdiSnapshot& gdi = *capture.gdi;
    const BOOL copied = BitBlt(gdi.memory, 0, 0, capture.width, capture.height, gdi.screen,
                              capture.bounds.left, capture.bounds.top, SRCCOPY | CAPTUREBLT);
    const BOOL flushed = copied && GdiFlush();
    if (!desktop_ready() || !same_display(capture)) return 2;
    if (!flushed) return 3;
    for (size_t offset = 3; offset < length; offset += 4) gdi.bits[offset] = 0xff;
    if (gdi.has_previous && std::memcmp(gdi.previous.get(), gdi.bits, length) == 0) return 1;
    std::memcpy(pixels, gdi.bits, length);
    std::memcpy(gdi.previous.get(), gdi.bits, length);
    gdi.has_previous = true;
    return 0;
}

int gdi_outcome(Capture& capture, int result) {
    if (result == 3) {
        if (capture.gdi_failures < kMaxGdiFailures) ++capture.gdi_failures;
        return capture.gdi_failures == kMaxGdiFailures ? 3 : 1;
    }
    if (result != 2) capture.gdi_failures = 0;
    return result;
}

bool ensure_staging(Capture& capture) {
    if (capture.staging) return true;
    if (!capture.device || !capture.width || !capture.height) return false;
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = capture.width;
    desc.Height = capture.height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    return SUCCEEDED(capture.device->CreateTexture2D(&desc, nullptr, &capture.staging));
}

// Refreshes `capture.latest` from the clean refcounted encoder slot when the Direct-only fast
// path skipped updating `capture.latest`, so neither readback nor pointer/reattach submits can
// ever emit a stale frame.
bool refresh_latest(Capture& capture) {
    if (!capture.has_latest || !capture.latest || !capture.context) return false;
    if (!capture.latest_stale) return true;
    if (!capture.latest_slot) {
        capture.has_latest = false;
        capture.latest_stale = false;
        return false;
    }
    if (capture.latest_slot_mutex) {
        if (capture.latest_slot_mutex->AcquireSync(0, 100) != S_OK) return false;
        capture.context->CopyResource(capture.latest.Get(), capture.latest_slot.Get());
        capture.latest_slot_mutex->ReleaseSync(0);
    } else {
        capture.context->CopyResource(capture.latest.Get(), capture.latest_slot.Get());
    }
    capture.latest_stale = false;
    capture.latest_slot.Reset();
    capture.latest_slot_mutex.Reset();
    return true;
}

int copy_latest(Capture& capture, uint8_t* pixels) {
    if (!refresh_latest(capture)) return 1;
    if (!ensure_staging(capture)) return 3;
    capture.context->CopyResource(capture.staging.Get(), capture.latest.Get());
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(capture.context->Map(capture.staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return 3;
    const size_t stride = static_cast<size_t>(capture.width) * 4;
    const bool fits = mapped.RowPitch >= stride;
    if (fits) {
        for (uint32_t row = 0; row < capture.height; ++row) {
            std::memcpy(pixels + static_cast<size_t>(row) * stride,
                        static_cast<uint8_t*>(mapped.pData) + static_cast<size_t>(row) * mapped.RowPitch, stride);
        }
    }
    capture.context->Unmap(capture.staging.Get(), 0);
    return fits ? 0 : 3;
}

// Hands the painter the shape duplication reported (again, after the device changed).
void upload_shape(Capture& capture) {
    if (!capture.painter || capture.shape.bits.empty()) return;
    rdx_pointer_painter_set_shape(capture.painter.get(), capture.shape.kind, capture.shape.width,
                                  capture.shape.height, capture.shape.pitch, capture.shape.bits.data(),
                                  capture.shape.bits.size());
}

// Reads the pointer position and shape of the frame held now. Duplication reports them with
// every frame, including the ones where only the pointer changed.
void update_pointer(Capture& capture, const DXGI_OUTDUPL_FRAME_INFO& info) {
    if (info.LastMouseUpdateTime.QuadPart == 0) return;
    capture.pointer_us = rdx_win_qpc_to_us(info.LastMouseUpdateTime.QuadPart);
    capture.pointer_x = info.PointerPosition.Position.x;
    capture.pointer_y = info.PointerPosition.Position.y;
    capture.pointer_visible = info.PointerPosition.Visible != 0;
    capture.pointer_pending = true;
    if (info.PointerShapeBufferSize == 0 || info.PointerShapeBufferSize > kMaxShapeBytes) return;
    PointerShape shape;
    shape.bits.resize(info.PointerShapeBufferSize);
    UINT required = 0;
    DXGI_OUTDUPL_POINTER_SHAPE_INFO shape_info{};
    if (FAILED(capture.duplication->GetFramePointerShape(info.PointerShapeBufferSize, shape.bits.data(),
                                                         &required, &shape_info))) return;
    shape.kind = shape_info.Type;
    shape.width = shape_info.Width;
    shape.height = shape_info.Height;
    shape.pitch = shape_info.Pitch;
    capture.shape = std::move(shape);
    upload_shape(capture);
}

// Reads DXGI dirty rectangles for the currently acquired duplication frame (up to 256 rects).
// Returns the number of rects stored in `capture.dirty_rects`, or 0 if unavailable.
uint32_t read_dirty_rects(Capture& capture, const DXGI_OUTDUPL_FRAME_INFO& info) {
    capture.dirty_rects.clear();
    if (info.TotalMetadataBufferSize == 0) return 0;
    constexpr size_t kMaxRects = 256;
    const size_t max_bytes = kMaxRects * sizeof(RECT);
    const UINT budget = static_cast<UINT>(std::min<size_t>(info.TotalMetadataBufferSize, max_bytes));
    const size_t count_cap = budget / sizeof(RECT);
    if (count_cap == 0) return 0;
    capture.dirty_rects.resize(count_cap);
    UINT required = 0;
    const HRESULT hr = capture.duplication->GetFrameDirtyRects(
        static_cast<UINT>(count_cap * sizeof(RECT)), capture.dirty_rects.data(), &required);
    if (FAILED(hr) || required == 0) {
        capture.dirty_rects.clear();
        return 0;
    }
    const size_t actual = std::min(count_cap, static_cast<size_t>(required) / sizeof(RECT));
    capture.dirty_rects.resize(actual);
    return static_cast<uint32_t>(actual);
}

// Copies `source` into a free ping-pong shared DXGI slot of `encoder`, optionally drawing the
// pointer directly into that slot (eliminating intermediate `composed` + `submit` 4K copies),
// and commits it with optional dirty-rect metadata. Returns true only when the encoder actually
// accepted and committed the frame.
bool submit_source(Capture& capture, void* encoder, ID3D11Texture2D* source, int64_t capture_us,
                   bool draw_pointer, const RECT* dirty_rects, uint32_t dirty_count) {
    if (!encoder || !source) return false;
    uint32_t status = rdx_win_enc::kFailed;
    uint32_t slot = 0;
    ID3D11Texture2D* dst = rdx_win_encoder_acquire_write_slot(
        encoder, capture.device.Get(), capture.width, capture.height, &slot);
    if (dst) {
        capture.context->CopyResource(dst, source);
        if (draw_pointer && capture.pointer_visible && capture.painter) {
            rdx_pointer_painter_draw(capture.painter.get(), dst, capture.pointer_x, capture.pointer_y);
        }
        status = rdx_win_encoder_commit_write_slot(encoder, slot, capture_us, dirty_rects, dirty_count);
    } else {
        // Fallback path if ping-pong acquire failed.
        status = rdx_win_encoder_submit_texture_dirty(encoder, source, capture_us, dirty_rects, dirty_count);
    }
    if (status != rdx_win_enc::kOk) return false;
    capture.drawing = draw_pointer;
    capture.pointer_pending = false;
    capture.last_submit = std::chrono::steady_clock::now();
    return true;
}

bool submit(Capture& capture, void* encoder, bool draw_pointer) {
    if (!refresh_latest(capture)) return false;
    // A pointer-only resubmit carries the pointer's own time, so the encoder does not count it as
    // a re-encode of the same capture.
    return submit_source(capture, encoder, capture.latest.Get(),
                         std::max(capture.latest_us, capture.pointer_us), draw_pointer, nullptr, 0);
}

// A newly attached encoder gets the newest frame at once, so it can start with a key frame
// even while the screen is still. `fed_encoder` is updated only when the commit actually succeeds,
// so a `reset_ring()` race never strands a restarted encoder on a still screen.
bool feed(Capture& capture, void* encoder, bool draw_pointer) {
    if (!encoder) {
        capture.fed_encoder = nullptr;
        return false;
    }
    if (!capture.has_latest || !submit(capture, encoder, draw_pointer)) {
        if (capture.fed_encoder == encoder) capture.fed_encoder = nullptr;
        return false;
    }
    capture.fed_encoder = encoder;
    return true;
}

// Keeps the screen a GDI look just took as the newest picture, for a duplication that has
// delivered no frame yet, and gives it to the encoder when one is set. Desktop Duplication can
// deliver none for as long as the screen stays still (on the PC a probe of all three outputs got
// none in 3 s), and the encoder would otherwise go on holding the picture of the duplication
// before, perhaps of another output or mode. The picture is kept also without an encoder, as a
// duplication frame is: capture takes its first look before a session attaches its encoder, a
// later look of the still screen finds nothing new, and the encoder attached then gets this one
// (`feed`). It is stamped no earlier than the recreation and becomes the floor of the frames
// that follow.
bool feed_gdi_picture(Capture& capture, const uint8_t* pixels, void* encoder, bool draw_pointer) {
    capture.context->UpdateSubresource(capture.latest.Get(), 0, nullptr, pixels, capture.width * 4, 0);
    capture.latest_us = std::max(rdx_win_host_time_us(), capture.floor_us);
    capture.floor_us = capture.latest_us;
    capture.has_latest = true;
    capture.latest_stale = false;
    capture.latest_slot.Reset();
    capture.latest_slot_mutex.Reset();
    return feed(capture, encoder, draw_pointer);
}

bool is_recoverable_dxgi_error(HRESULT result) {
    return result == DXGI_ERROR_ACCESS_LOST || result == DXGI_ERROR_DEVICE_REMOVED ||
           result == DXGI_ERROR_DEVICE_RESET;
}

// Sends the encoder a new picture when only the pointer changed since the last one (the
// screen under it is the same), or when drawing the pointer was switched on or off, so the
// pointer moves on an idle desktop. These follow Direct media's capture rate, and the newest
// position wins when a change has to wait.
void flush_pointer(Capture& capture, void* encoder, bool draw_pointer) {
    if (draw_pointer != capture.drawing) {
        capture.pointer_pending = true;
    } else if (!draw_pointer) {
        capture.pointer_pending = false;
    }
    if (!capture.pointer_pending || !encoder || !capture.has_latest ||
        std::chrono::steady_clock::now() - capture.last_submit < capture.pointer_interval) return;
    submit(capture, encoder, draw_pointer);
}

// 0 with a new frame (its pixels copied when `want_pixels`), 1 with none, 2 when the desktop
// or display changed, 3 on failure.
int next_dxgi(Capture& capture, uint8_t* pixels, uint32_t timeout_ms, void* encoder, bool want_pixels,
              bool draw_pointer, int* copied) {
    DXGI_OUTDUPL_FRAME_INFO info{};
    ComPtr<IDXGIResource> resource;
    HRESULT result = capture.duplication->AcquireNextFrame(timeout_ms, &info, &resource);
    if (result == DXGI_ERROR_WAIT_TIMEOUT) {
        flush_pointer(capture, encoder, draw_pointer);
        return 1;
    }
    if (is_recoverable_dxgi_error(result)) return 2;
    if (FAILED(result)) return 3;
    update_pointer(capture, info);
    if (info.LastPresentTime.QuadPart == 0) {
        const HRESULT release_result = capture.duplication->ReleaseFrame();
        if (is_recoverable_dxgi_error(release_result)) return 2;
        if (FAILED(release_result)) return 3;
        if (!desktop_ready() || !same_display(capture)) return 2;
        flush_pointer(capture, encoder, draw_pointer);
        return 1;
    }
    ComPtr<ID3D11Texture2D> texture;
    result = resource.Get() ? resource.As(&texture) : E_FAIL;
    if (SUCCEEDED(result)) {
        D3D11_TEXTURE2D_DESC desc{};
        texture->GetDesc(&desc);
        if (desc.Width != capture.width || desc.Height != capture.height ||
            desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM) result = E_FAIL;
    }
    uint32_t dirty_count = 0;
    uint32_t acquired_slot = 0;
    bool has_acquired_slot = false;
    bool copied_to_latest = false;
    ComPtr<ID3D11Texture2D> acquired_tex;
    if (SUCCEEDED(result)) {
        dirty_count = read_dirty_rects(capture, info);
        capture.latest_us = std::max(rdx_win_qpc_to_us(info.LastPresentTime.QuadPart), capture.floor_us);
        // Zero-copy ping-pong fast path: copy directly from DXGI into a free encoder shared slot.
        // Try acquiring the slot first so that if acquire fails we fall back to copying `texture`
        // into `capture.latest` before releasing the DXGI frame. The slot is committed ONLY AFTER
        // `desktop_ready() && same_display(capture)` passes below.
        if (encoder) {
            ID3D11Texture2D* dst = rdx_win_encoder_acquire_write_slot(
                encoder, capture.device.Get(), capture.width, capture.height, &acquired_slot);
            if (dst) {
                acquired_tex = dst;
                capture.context->CopyResource(dst, texture.Get());
                if (draw_pointer && capture.pointer_visible && capture.painter) {
                    rdx_pointer_painter_draw(capture.painter.get(), dst, capture.pointer_x, capture.pointer_y);
                }
                has_acquired_slot = true;
            }
        }
        const bool need_latest = !has_acquired_slot || want_pixels || draw_pointer || !capture.has_latest;
        if (need_latest) {
            capture.context->CopyResource(capture.latest.Get(), texture.Get());
            capture.has_latest = true;
            capture.latest_stale = false;
            capture.latest_slot.Reset();
            capture.latest_slot_mutex.Reset();
            copied_to_latest = true;
        }
    }
    texture.Reset();
    resource.Reset();
    auto abort_slot = [&]() {
        if (!has_acquired_slot) return;
        rdx_win_encoder_abort_write_slot(encoder, acquired_slot);
        if (acquired_tex && acquired_tex.Get() == capture.latest_slot.Get()) {
            capture.has_latest = false;
            capture.latest_stale = false;
            capture.latest_slot.Reset();
            capture.latest_slot_mutex.Reset();
        }
    };
    const HRESULT release_result = capture.duplication->ReleaseFrame();
    if (is_recoverable_dxgi_error(release_result)) {
        abort_slot();
        return 2;
    }
    if (FAILED(release_result)) {
        abort_slot();
        return 3;
    }
    if (!desktop_ready() || !same_display(capture)) {
        abort_slot();
        return 2;
    }
    if (FAILED(result)) {
        abort_slot();
        return is_recoverable_dxgi_error(result) ? 2 : 3;
    }
    bool fed = false;
    if (has_acquired_slot) {
        const uint32_t committed = rdx_win_encoder_commit_write_slot(
            encoder, acquired_slot, std::max(capture.latest_us, capture.pointer_us),
            capture.dirty_rects.data(), dirty_count);
        if (!copied_to_latest) {
            // `draw_pointer` was false, so `acquired_tex` holds the clean newest desktop picture.
            capture.latest_slot = acquired_tex;
            capture.latest_slot_mutex.Reset();
            acquired_tex.As(&capture.latest_slot_mutex);
            capture.latest_stale = true;
        }
        if (committed == rdx_win_enc::kOk) {
            capture.drawing = draw_pointer;
            capture.pointer_pending = false;
            capture.last_submit = std::chrono::steady_clock::now();
            capture.fed_encoder = encoder;
            fed = true;
        } else {
            // Commit lost a race with reset_ring(): do not mark fed_encoder or clear
            // pointer_pending; immediately retry via capture.latest so a restarted encoder is not
            // stranded on a still screen.
            if (capture.fed_encoder == encoder) capture.fed_encoder = nullptr;
            fed = feed(capture, encoder, draw_pointer);
        }
    } else {
        fed = feed(capture, encoder, draw_pointer);
    }
    capture.is_fed = fed;
    if (!want_pixels) return 0;
    const int pixels_result = copy_latest(capture, pixels);
    *copied = pixels_result == 0;
    if (pixels_result == 0) return 0;
    return (capture.device && FAILED(capture.device->GetDeviceRemovedReason())) ? 2 : 3;
}

bool test_target_active(HWND window) {
    if (!desktop_ready() || !IsWindow(window) || GetForegroundWindow() != window) return false;
    DWORD process = 0;
    GetWindowThreadProcessId(window, &process);
    return process == GetCurrentProcessId();
}

bool owned_point(HWND window, POINT point, int radius) {
    RECT client{};
    if (!GetClientRect(window, &client)) return false;
    POINT origin{client.left, client.top};
    POINT end{client.right, client.bottom};
    if (!ClientToScreen(window, &origin) || !ClientToScreen(window, &end)) return false;
    RECT screen{origin.x, origin.y, end.x, end.y};
    for (int y = -radius; y <= radius; ++y) {
        for (int x = -radius; x <= radius; ++x) {
            POINT sample{point.x + x, point.y + y};
            if (!PtInRect(&screen, sample)) return false;
            HWND hit = WindowFromPoint(sample);
            if (!hit || (hit != window && !IsChild(window, hit))) return false;
        }
    }
    return true;
}

int send(HWND window, INPUT& input) {
    if (!test_target_active(window)) return 0;
    return SendInput(1, &input, sizeof(INPUT)) == 1 ? 1 : 0;
}

int send_pointer(HWND window, INPUT& input, POINT point, int radius) {
    if (!test_target_active(window) || !owned_point(window, point, radius)) return 0;
    return SendInput(1, &input, sizeof(INPUT)) == 1 ? 1 : 0;
}

int send_at_cursor(HWND window, INPUT& input) {
    POINT point{};
    return GetCursorPos(&point) ? send_pointer(window, input, point, 0) : 0;
}

int send_release(HWND window, INPUT& input) {
    const bool certain = test_target_active(window);
    if (SendInput(1, &input, sizeof(INPUT)) != 1) return 0;
    return certain && test_target_active(window) ? 1 : 2;
}

bool primary_point(uint16_t x, uint16_t y, POINT& point, LONG& absolute_x, LONG& absolute_y) {
    const int width = GetSystemMetrics(SM_CXSCREEN);
    const int height = GetSystemMetrics(SM_CYSCREEN);
    const int virtual_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
    const int virtual_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
    const int virtual_width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    const int virtual_height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    if (width < 1 || height < 1 || virtual_width < 1 || virtual_height < 1 ||
        virtual_width > 65535 || virtual_height > 65535) return false;
    const int pixel_x = static_cast<int>(static_cast<uint64_t>(x) * (width - 1) / 65535);
    const int pixel_y = static_cast<int>(static_cast<uint64_t>(y) * (height - 1) / 65535);
    point = {pixel_x, pixel_y};
    absolute_x = static_cast<LONG>(static_cast<int64_t>(pixel_x - virtual_x) * 65535 /
                                   (virtual_width > 1 ? virtual_width - 1 : 1));
    absolute_y = static_cast<LONG>(static_cast<int64_t>(pixel_y - virtual_y) * 65535 /
                                   (virtual_height > 1 ? virtual_height - 1 : 1));
    return true;
}

INPUT key_input(uint16_t scan, int extended, bool down) {
    INPUT input{};
    input.type = INPUT_KEYBOARD;
    input.ki.wScan = scan;
    input.ki.dwFlags = KEYEVENTF_SCANCODE | (down ? 0 : KEYEVENTF_KEYUP);
    if (extended) input.ki.dwFlags |= KEYEVENTF_EXTENDEDKEY;
    return input;
}
}

// Capture reports physical pixels from DXGI; user32 metrics and SendInput must agree.
extern "C" int rdx_enable_per_monitor_dpi() {
    if (SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)) return 1;
    // A manifest, the launching environment, or an earlier call may already have fixed the
    // process mode (an SSH-launched process starts per-monitor v1). Capture, SendInput, and
    // cursor positions only need unvirtualized physical pixels, which either per-monitor mode gives.
    return GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()) ==
                   DPI_AWARENESS_PER_MONITOR_AWARE
               ? 1
               : 0;
}

namespace {
// One output attached to the desktop, with its adapter, as DXGI lists them.
struct FoundOutput {
    ComPtr<IDXGIAdapter1> adapter;
    ComPtr<IDXGIOutput> output;
    DXGI_OUTPUT_DESC desc{};
    OutputKey key{};
    bool is_primary = false;
};

bool same_adapter(const OutputKey& a, const OutputKey& b) {
    return a.adapter_low == b.adapter_low && a.adapter_high == b.adapter_high;
}

bool same_key(const OutputKey& a, const OutputKey& b) {
    return same_adapter(a, b) && wcsncmp(a.device_name, b.device_name, 32) == 0;
}

// Every output attached to the desktop, in the order EnumAdapters1 and EnumOutputs give. An
// adapter whose outputs cannot be read lists none. False when DXGI could not be asked.
bool attached_outputs(std::vector<FoundOutput>& found) {
    ComPtr<IDXGIFactory1> factory;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return false;
    for (UINT ai = 0; ai < 32; ++ai) {
        ComPtr<IDXGIAdapter1> adapter;
        HRESULT result = factory->EnumAdapters1(ai, &adapter);
        if (result == DXGI_ERROR_NOT_FOUND) break;
        if (FAILED(result)) return false;
        DXGI_ADAPTER_DESC1 adapter_desc{};
        if (FAILED(adapter->GetDesc1(&adapter_desc))) continue;
        for (UINT oi = 0; oi < 32; ++oi) {
            ComPtr<IDXGIOutput> output;
            result = adapter->EnumOutputs(oi, &output);
            if (FAILED(result)) break;
            FoundOutput entry;
            MONITORINFO info{};
            info.cbSize = sizeof(info);
            if (FAILED(output->GetDesc(&entry.desc)) || !entry.desc.AttachedToDesktop ||
                !GetMonitorInfoW(entry.desc.Monitor, &info)) continue;
            entry.adapter = adapter;
            entry.output = output;
            entry.key.adapter_low = adapter_desc.AdapterLuid.LowPart;
            entry.key.adapter_high = adapter_desc.AdapterLuid.HighPart;
            std::memcpy(entry.key.device_name, entry.desc.DeviceName, sizeof(entry.key.device_name));
            entry.key.device_name[31] = 0;
            entry.is_primary = (info.dwFlags & MONITORINFOF_PRIMARY) != 0;
            found.push_back(std::move(entry));
        }
    }
    return true;
}

// Finds the output to capture and makes the device, duplication and textures for it: the
// `selected` one, which must be on the adapter that drives the primary output (the encoder's),
// or the primary when none is selected. 0 on success, 3 on failure (also a rotated output), 4
// when the display exceeds the frame bound, 5 when the selected output is not attached or is on
// another adapter. The pointer painter is optional: without it the picture just carries no
// pointer.
int open_display(Capture& capture, const OutputKey* selected) {
    if (!desktop_ready()) return 3;
    std::vector<FoundOutput> outputs;
    if (!attached_outputs(outputs)) return 3;
    const FoundOutput* primary = nullptr;
    const FoundOutput* chosen = nullptr;
    for (const FoundOutput& entry : outputs) {
        if (entry.is_primary && !primary) primary = &entry;
        if (selected && !chosen && same_key(entry.key, *selected)) chosen = &entry;
    }
    if (!selected) {
        chosen = primary;
    } else if (!chosen || !primary || !same_adapter(chosen->key, primary->key)) {
        return 5;
    }
    if (!chosen) return 3;
    ComPtr<IDXGIAdapter1> chosen_adapter = chosen->adapter;
    ComPtr<IDXGIOutput1> chosen_output;
    if (FAILED(chosen->output.As(&chosen_output))) return 3;
    const DXGI_OUTPUT_DESC output_desc = chosen->desc;
    const OutputKey chosen_key = chosen->key;
    if (output_desc.Rotation != DXGI_MODE_ROTATION_IDENTITY) return 3;
    const RECT bounds = output_desc.DesktopCoordinates;
    const int w = bounds.right - bounds.left;
    const int h = bounds.bottom - bounds.top;
    if (w <= 0 || h <= 0 || w > static_cast<int>(kMaxDimension) ||
        h > static_cast<int>(kMaxDimension) || static_cast<uint64_t>(w) * h > kMaxPixels) return 4;
    D3D_FEATURE_LEVEL level{};
    // Video support lets the Direct media encoder convert and encode on this device; an
    // adapter without it still captures for WebRTC.
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    HRESULT result = D3D11CreateDevice(chosen_adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                       D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                       nullptr, 0, D3D11_SDK_VERSION, &device, &level, &context);
    if (FAILED(result)) {
        result = D3D11CreateDevice(chosen_adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                   D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION,
                                   &device, &level, &context);
    }
    ComPtr<IDXGIOutputDuplication> duplication;
    if (FAILED(result) || FAILED(chosen_output->DuplicateOutput(device.Get(), &duplication))) return 3;
    D3D11_TEXTURE2D_DESC texture{};
    texture.Width = static_cast<UINT>(w);
    texture.Height = static_cast<UINT>(h);
    texture.MipLevels = 1;
    texture.ArraySize = 1;
    texture.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    texture.SampleDesc.Count = 1;
    texture.Usage = D3D11_USAGE_DEFAULT;
    texture.CPUAccessFlags = 0;
    texture.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    ComPtr<ID3D11Texture2D> latest;
    if (FAILED(device->CreateTexture2D(&texture, nullptr, &latest))) return 3;
    std::unique_ptr<void, PainterDeleter> painter(rdx_pointer_painter_create(device.Get()));

    capture.device = device;
    capture.context = context;
    capture.duplication = duplication;
    capture.output = chosen_output;
    capture.staging.Reset();
    capture.latest = latest;
    capture.painter = std::move(painter);
    capture.monitor = output_desc.Monitor;
    capture.bounds = bounds;
    capture.width = static_cast<uint32_t>(w);
    capture.height = static_cast<uint32_t>(h);
    capture.is_pinned = selected != nullptr;
    // The pointer kept across a recreation is the output's own: another output's position
    // would be drawn on this one until the new duplication reports the pointer.
    if (!same_key(capture.key, chosen_key)) {
        capture.pointer_visible = false;
        capture.pointer_x = 0;
        capture.pointer_y = 0;
        capture.pointer_pending = true;
    }
    capture.key = chosen_key;
    upload_shape(capture);
    return 0;
}

// Drops everything made for the display, for recreating it. The pointer shape and position
// stay, for the same output: the new duplication reports them again only when they change.
void close_display(Capture& capture) {
    capture.duplication.Reset();
    capture.output.Reset();
    capture.staging.Reset();
    capture.latest.Reset();
    capture.latest_slot.Reset();
    capture.latest_slot_mutex.Reset();
    capture.dirty_rects.clear();
    capture.painter.reset();
    capture.context.Reset();
    capture.device.Reset();
    capture.gdi.reset();
    capture.has_latest = false;
    capture.latest_stale = false;
    capture.has_frame = false;
    capture.fed_encoder = nullptr;
    capture.mode = CaptureMode::AwaitFirstDxgi;
    capture.last_dxgi_frame = {};
    capture.next_gdi_probe = {};
    capture.gdi_failures = 0;
}
}  // namespace

// Opens capture of the `selected` output, or of the primary when it is null (see
// `open_display` for the answers).
extern "C" int rdx_capture_open(void** handle, const OutputKey* selected, uint32_t* width, uint32_t* height,
                                  int32_t* left, int32_t* top) {
    if (!handle || !width || !height || !left || !top || !desktop_ready()) return 3;
    std::unique_ptr<Capture> capture(new (std::nothrow) Capture());
    if (!capture) return 3;
    const int opened = open_display(*capture, selected);
    if (opened != 0) return opened;
    *width = capture->width;
    *height = capture->height;
    *left = capture->bounds.left;
    *top = capture->bounds.top;
    *handle = capture.release();
    return 0;
}

// Recreates the duplication, the device and the textures after the desktop or display changed
// (a mode change, the lock screen, the secure desktop), or to show another output, on the
// `selected` output or the primary when it is null, and reports that display's geometry as it
// is now. 0 when recreated, 1 when the input desktop is not the default one or the session is
// not the active one (nothing was tried, and the duplication there was is kept; ask again
// later), 3 when it could not be made, 4 when the display exceeds the frame bound, 5 when the
// selected output is not attached or is on another adapter than the primary.
extern "C" int rdx_capture_recover(void* handle, const OutputKey* selected, uint32_t* width, uint32_t* height,
                                     int32_t* left, int32_t* top) {
    auto* capture = static_cast<Capture*>(handle);
    if (!capture || !width || !height || !left || !top) return 3;
    if (!desktop_ready()) return 1;
    close_display(*capture);
    capture->floor_us = rdx_win_host_time_us();
    const int opened = open_display(*capture, selected);
    if (opened != 0) return opened;
    *width = capture->width;
    *height = capture->height;
    *left = capture->bounds.left;
    *top = capture->bounds.top;
    return 0;
}

// 1 while the input desktop is the shared session's Default desktop, else 0.
extern "C" int rdx_desktop_shared() {
    return desktop_ready() ? 1 : 0;
}

// 1 when the frame the last rdx_capture_next_direct delivered went to its encoder, else 0.
extern "C" int rdx_capture_fed(void* handle) {
    const auto* capture = static_cast<const Capture*>(handle);
    return capture && capture->is_fed ? 1 : 0;
}

// The key of the output capture shows. 1 with it, 0 while capture has no output (a recovery
// that failed).
extern "C" int rdx_capture_output(void* handle, OutputKey* out) {
    const auto* capture = static_cast<const Capture*>(handle);
    if (!capture || !out || !capture->output) return 0;
    *out = capture->key;
    return 1;
}

namespace {
// What the display configuration says of one source (one desktop output): how many targets
// show it, and whether one of them is the computer's own panel.
struct SourceUse {
    wchar_t name[32];
    uint32_t targets = 0;
    bool is_built_in = false;
};

bool is_built_in(DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY technology) {
    return technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL ||
           technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED ||
           technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED;
}

// The active display paths by source, keyed by the source's device name. Empty when the
// configuration cannot be read; the outputs are then listed with neither flag.
std::vector<SourceUse> source_uses() {
    std::vector<SourceUse> uses;
    UINT32 path_count = 0;
    UINT32 mode_count = 0;
    if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &path_count, &mode_count) != ERROR_SUCCESS) return uses;
    std::vector<DISPLAYCONFIG_PATH_INFO> paths(path_count);
    std::vector<DISPLAYCONFIG_MODE_INFO> modes(mode_count);
    if (QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &path_count, paths.data(), &mode_count, modes.data(),
                           nullptr) != ERROR_SUCCESS) return uses;
    paths.resize(path_count);
    for (const DISPLAYCONFIG_PATH_INFO& path : paths) {
        DISPLAYCONFIG_SOURCE_DEVICE_NAME source{};
        source.header.type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = sizeof(source);
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        if (DisplayConfigGetDeviceInfo(&source.header) != ERROR_SUCCESS) continue;
        auto use = std::find_if(uses.begin(), uses.end(), [&](const SourceUse& known) {
            return wcsncmp(known.name, source.viewGdiDeviceName, 32) == 0;
        });
        if (use == uses.end()) {
            SourceUse added{};
            std::memcpy(added.name, source.viewGdiDeviceName, sizeof(added.name));
            added.name[31] = 0;
            uses.push_back(added);
            use = uses.end() - 1;
        }
        ++use->targets;
        if (is_built_in(path.targetInfo.outputTechnology)) use->is_built_in = true;
    }
    return uses;
}

// Hz of the output's current mode; 0 when unknown (Windows reports 0 or 1 for the hardware's
// default).
uint32_t refresh_hz(const wchar_t* device_name) {
    DEVMODEW mode{};
    mode.dmSize = sizeof(mode);
    if (!EnumDisplaySettingsW(device_name, ENUM_CURRENT_SETTINGS, &mode)) return 0;
    return mode.dmDisplayFrequency > 1 ? mode.dmDisplayFrequency : 0;
}

// The monitor's effective DPI; 0 when unknown.
uint32_t effective_dpi(HMONITOR monitor) {
    UINT x = 0;
    UINT y = 0;
    return SUCCEEDED(GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &x, &y)) ? x : 0;
}
}  // namespace

// Describes up to `capacity` of the outputs attached to the desktop into `outputs`, in the order
// DXGI lists them (outputs.rs reads them). Returns how many, or -1 when DXGI could not be asked.
extern "C" int32_t rdx_capture_outputs(OutputDescription* outputs, uint32_t capacity) {
    if (!outputs && capacity) return -1;
    std::vector<FoundOutput> found;
    if (!attached_outputs(found)) return -1;
    const std::vector<SourceUse> uses = source_uses();
    uint32_t count = 0;
    for (const FoundOutput& entry : found) {
        if (count == capacity) break;
        OutputDescription description{};
        description.key = entry.key;
        description.left = entry.desc.DesktopCoordinates.left;
        description.top = entry.desc.DesktopCoordinates.top;
        description.right = entry.desc.DesktopCoordinates.right;
        description.bottom = entry.desc.DesktopCoordinates.bottom;
        description.rotation = static_cast<uint32_t>(entry.desc.Rotation);
        description.refresh_hz = refresh_hz(entry.desc.DeviceName);
        description.dpi = effective_dpi(entry.desc.Monitor);
        if (entry.is_primary) description.flags |= kOutputPrimary;
        for (const SourceUse& use : uses) {
            if (wcsncmp(use.name, entry.key.device_name, 32) != 0) continue;
            if (use.is_built_in) description.flags |= kOutputBuiltIn;
            if (use.targets > 1) description.flags |= kOutputMirrored;
        }
        outputs[count++] = description;
    }
    return static_cast<int32_t>(count);
}

// Hz of the current mode of the output capture shows; 0 when unknown or while capture has no output
// (a recovery that failed). Direct media samples at this rate (direct.rs, direct_frame_rate).
extern "C" uint32_t rdx_capture_refresh_hz(void* handle) {
    const auto* capture = static_cast<const Capture*>(handle);
    if (!capture || !capture->output) return 0;
    DXGI_OUTPUT_DESC desc{};
    if (FAILED(capture->output->GetDesc(&desc))) return 0;
    return refresh_hz(desc.DeviceName);
}

// Names the display being captured: its monitor and device name. A recovery that moved capture
// to another monitor of the same size is told apart from one that kept the display.
extern "C" uint64_t rdx_capture_display_token(void* handle) {
    const auto* capture = static_cast<const Capture*>(handle);
    if (!capture) return 0;
    uint64_t hash = 1469598103934665603ull ^ reinterpret_cast<uintptr_t>(capture->monitor);
    DXGI_OUTPUT_DESC desc{};
    if (capture->output && SUCCEEDED(capture->output->GetDesc(&desc))) {
        for (const wchar_t* c = desc.DeviceName; *c; ++c) hash = (hash ^ static_cast<uint64_t>(*c)) * 1099511628211ull;
    }
    return hash;
}

// Waits up to `timeout_ms` for a new desktop frame. Returns 0 with one, 1 with none, 2 when
// the desktop or display changed, 3 on failure, and 5 when duplication missed a change while
// `encoder` is set. A new duplication frame goes to `encoder` (a Direct media encoder, or null)
// on the GPU; its pixels are copied only when `want_pixels`, and `*copied` says whether
// `pixels` now holds a new frame. With `draw_pointer` the picture the encoder gets has the
// pointer drawn in, and a change of the pointer alone sends it a new one, at most once every
// `pointer_interval_us` (0 keeps the interval set before). Until a new
// duplication delivers its first frame, a GDI look's picture goes to `encoder` too. The GDI
// fallback itself only copies pixels, so it is never chosen while an encoder is set: 5 asks the
// caller to recreate duplication instead, and 2 does where GDI was chosen before the encoder
// was set.
extern "C" int rdx_capture_next_direct(void* handle, uint8_t* pixels, size_t length, uint32_t timeout_ms,
                                       void* encoder, int want_pixels, int draw_pointer,
                                       uint32_t pointer_interval_us, int* copied) {
    auto* capture = static_cast<Capture*>(handle);
    if (!capture || !pixels || !copied || length != static_cast<size_t>(capture->width) * capture->height * 4) {
        return 3;
    }
    if (pointer_interval_us) capture->pointer_interval = std::chrono::microseconds(pointer_interval_us);
    *copied = 0;
    capture->is_fed = false;
    // No output means a recovery that failed: ask for another.
    if (!capture->output || !desktop_ready() || !same_display(*capture)) return 2;
    if (capture->mode == CaptureMode::Gdi) {
        if (encoder) return 2;
        const auto now = std::chrono::steady_clock::now();
        if (now < capture->next_gdi_probe) return 1;
        const int result = next_gdi(*capture, pixels, length);
        if (result == 0) capture->has_frame = true;
        *copied = result == 0;
        capture->next_gdi_probe = now + std::chrono::milliseconds(result == 0 ? 67 : 100);
        return gdi_outcome(*capture, result);
    }

    if (encoder != capture->fed_encoder) {
        capture->is_fed = feed(*capture, encoder, draw_pointer != 0);
    }
    const int result =
        next_dxgi(*capture, pixels, timeout_ms, encoder, want_pixels != 0, draw_pointer != 0, copied);
    if (result == 0) {
        capture->has_frame = true;
        capture->mode = CaptureMode::Dxgi;
        capture->gdi.reset();
        capture->last_dxgi_frame = std::chrono::steady_clock::now();
        capture->next_gdi_probe = std::chrono::steady_clock::time_point{};
        capture->gdi_failures = 0;
        return 0;
    }
    if (result != 1) return result;
    // Once Desktop Duplication has delivered a frame while a Direct encoder is attached, stay on
    // DXGI rather than polling an idle desktop with full-screen CPU GDI BitBlt every 250 ms.
    if (encoder && capture->mode == CaptureMode::Dxgi) return 1;
    const auto now = std::chrono::steady_clock::now();
    if (capture->mode == CaptureMode::Dxgi &&
        now - capture->last_dxgi_frame < std::chrono::milliseconds(500)) return 1;
    if (now < capture->next_gdi_probe) return 1;

    if (!capture->gdi) {
        std::unique_ptr<GdiSnapshot> gdi(new (std::nothrow) GdiSnapshot());
        if (!gdi || !gdi->open(capture->width, capture->height, length)) {
            if (!desktop_ready() || !same_display(*capture)) return 2;
            capture->next_gdi_probe = now + std::chrono::milliseconds(250);
            return gdi_outcome(*capture, 3);
        }
        capture->gdi = std::move(gdi);
    }
    const bool had_previous = capture->gdi->has_previous;
    const bool was_unreported = capture->gdi->has_unreported_change;
    const int fallback = next_gdi(*capture, pixels, length);
    if (fallback == 0) capture->has_frame = true;
    *copied = fallback == 0;
    capture->next_gdi_probe = now + std::chrono::milliseconds(250);
    if (fallback == 0 && had_previous) capture->gdi->has_unreported_change = true;
    // Duplication missed a change for a whole probe interval (before the first DXGI frame when a
    // Direct encoder is set, or mid-session without one). Capture never leaves for GDI while a
    // Direct encoder is set, so with one duplication is recreated instead.
    const bool has_missed = was_unreported && (fallback == 0 || fallback == 1);
    if (has_missed && encoder) {
        *copied = 0;
        return 5;
    }
    if (fallback == 0 && capture->mode == CaptureMode::AwaitFirstDxgi) {
        capture->is_fed = feed_gdi_picture(*capture, pixels, encoder, draw_pointer != 0);
    }
    if (has_missed) {
        capture->mode = CaptureMode::Gdi;
        capture->next_gdi_probe = now + std::chrono::milliseconds(67);
        capture->duplication.Reset();
        capture->staging.Reset();
        capture->latest.Reset();
        capture->latest_slot.Reset();
        capture->latest_slot_mutex.Reset();
        capture->dirty_rects.clear();
        capture->painter.reset();
        capture->has_latest = false;
        capture->latest_stale = false;
        capture->context.Reset();
        capture->device.Reset();
    }
    return gdi_outcome(*capture, fallback);
}

// Copies the newest duplication frame's pixels, for a WebRTC frame that was skipped when it
// arrived. 0 when copied, 1 when there is no such frame (or capture fell back to GDI), 3 on
// failure.
extern "C" int rdx_capture_copy_latest(void* handle, uint8_t* pixels, size_t length) {
    auto* capture = static_cast<Capture*>(handle);
    if (!capture || !pixels || length != static_cast<size_t>(capture->width) * capture->height * 4) return 3;
    if (capture->mode == CaptureMode::Gdi) return 1;
    return copy_latest(*capture, pixels);
}

extern "C" void rdx_capture_close(void* handle) { delete static_cast<Capture*>(handle); }

namespace {
// `side` of a picture whose longer side is `longest`, fitted inside `max_edge` and never larger
// than it was, rounded as the host's thumbnail fits a picture.
uint32_t fitted_side(uint32_t side, uint32_t longest, uint32_t max_edge) {
    if (longest <= max_edge) return side;
    const uint64_t scaled = (static_cast<uint64_t>(side) * max_edge + longest / 2) / longest;
    return scaled == 0 ? 1 : static_cast<uint32_t>(scaled);
}
}

// One still picture of the primary monitor, for a thumbnail: GDI stretches it with HALFTONE to
// the size that fits `max_edge` into a 32-bit top-down DIB, whose BGRA rows (no padding) are
// copied to `pixels` (`capacity` bytes) with the size in *width and *height. It opens nothing a
// session's capture holds, so Desktop Duplication goes on untouched, and releases every GDI
// object on every path. Physical pixels, as capture reads them, once the process is per-monitor
// DPI aware. 0 when copied; 1 while the input desktop is not this session's Default desktop (the
// lock screen, the secure desktop, another session) or there is no primary monitor; 2 when GDI
// failed.
extern "C" int rdx_snapshot_primary(uint32_t max_edge, uint8_t* pixels, size_t capacity, uint32_t* width,
                                    uint32_t* height) {
    if (!pixels || !width || !height || max_edge == 0) return 2;
    if (!public_desktop_ready()) return 1;
    PrimaryMonitor primary;
    EnumDisplayMonitors(nullptr, nullptr, find_primary_monitor, reinterpret_cast<LPARAM>(&primary));
    if (!primary.monitor) return 1;
    const RECT bounds = primary.info.rcMonitor;
    if (bounds.right <= bounds.left || bounds.bottom <= bounds.top) return 1;
    const auto source_width = static_cast<uint32_t>(bounds.right - bounds.left);
    const auto source_height = static_cast<uint32_t>(bounds.bottom - bounds.top);
    const uint32_t longest = std::max(source_width, source_height);
    const uint32_t out_width = fitted_side(source_width, longest, max_edge);
    const uint32_t out_height = fitted_side(source_height, longest, max_edge);
    const size_t length = static_cast<size_t>(out_width) * out_height * 4;
    if (length > capacity) return 2;
    GdiSnapshot gdi;
    if (!gdi.open(out_width, out_height, length)) return 2;
    if (!SetStretchBltMode(gdi.memory, HALFTONE) || !SetBrushOrgEx(gdi.memory, 0, 0, nullptr)) return 2;
    const BOOL copied = StretchBlt(gdi.memory, 0, 0, static_cast<int>(out_width), static_cast<int>(out_height),
                                   gdi.screen, bounds.left, bounds.top, static_cast<int>(source_width),
                                   static_cast<int>(source_height), SRCCOPY | CAPTUREBLT);
    const BOOL flushed = copied && GdiFlush();
    // A desktop that switched meanwhile (the lock screen came up) gave a picture of another one.
    if (!public_desktop_ready()) return 1;
    if (!flushed) return 2;
    std::memcpy(pixels, gdi.bits, length);
    *width = out_width;
    *height = out_height;
    return 0;
}

extern "C" int rdx_public_identity(PublicIdentity* out) {
    if (!out) return 0;
    PublicIdentity identity{};
    if (!current_public_identity(identity)) return 0;
    *out = identity;
    return 1;
}

extern "C" int rdx_capture_identity(void* handle, PublicIdentity* out) {
    const auto* capture = static_cast<const Capture*>(handle);
    if (!capture || !out || !capture->has_frame || !desktop_ready() || !same_display(*capture)) return 0;
    PublicIdentity identity{};
    DXGI_OUTPUT_DESC desc{};
    if (!monitor_identity(capture->monitor, identity) || FAILED(capture->output->GetDesc(&desc)) ||
        identity.monitor != reinterpret_cast<uintptr_t>(capture->monitor) ||
        identity.left != capture->bounds.left || identity.top != capture->bounds.top ||
        identity.right != capture->bounds.right || identity.bottom != capture->bounds.bottom ||
        wcscmp(identity.output_name, desc.DeviceName) != 0 ||
        !same_display(*capture) || !public_identity_matches(&identity)) return 0;
    *out = identity;
    return 1;
}

extern "C" int rdx_public_check(const PublicIdentity* identity) {
    return public_identity_matches(identity) ? 1 : 0;
}

// SendInput reaches applications only while this process may inject into the active
// input desktop; a locked, secure, or foreign desktop denies journal-playback access.
extern "C" int rdx_public_input_ready(const PublicIdentity* identity) {
    if (!public_identity_matches(identity)) return 0;
    HDESK desktop = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS | DESKTOP_JOURNALPLAYBACK);
    if (!desktop) return 0;
    wchar_t name[64]{};
    DWORD length = 0;
    const bool ready = GetUserObjectInformationW(desktop, UOI_NAME, name, sizeof(name), &length) &&
                       wcscmp(name, L"Default") == 0;
    CloseDesktop(desktop);
    return ready && public_identity_matches(identity) ? 1 : 0;
}

// Moves the pointer to `pixel_x`, `pixel_y` in desktop pixels, which lies on the output the
// identity names (the caller maps the viewer's point over that output's rectangle).
// `send_public` synchronously brackets `SendInput` with `public_identity_matches`.
extern "C" int rdx_public_move(const PublicIdentity* identity, int32_t pixel_x, int32_t pixel_y) {
    if (!identity) return 0;
    const RECT bounds{identity->left, identity->top, identity->right, identity->bottom};
    if (!PtInRect(&bounds, POINT{pixel_x, pixel_y})) return 0;
    const int virtual_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
    const int virtual_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
    const int virtual_width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    const int virtual_height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    if (virtual_width < 1 || virtual_height < 1 || virtual_width > 65535 || virtual_height > 65535) return 0;
    if (pixel_x < virtual_x || pixel_y < virtual_y ||
        pixel_x >= static_cast<int64_t>(virtual_x) + virtual_width ||
        pixel_y >= static_cast<int64_t>(virtual_y) + virtual_height) return 0;
    INPUT input{};
    input.type = INPUT_MOUSE;
    input.mi.dx = static_cast<LONG>((static_cast<int64_t>(pixel_x) - virtual_x) * 65535 /
                                    (virtual_width > 1 ? virtual_width - 1 : 1));
    input.mi.dy = static_cast<LONG>((static_cast<int64_t>(pixel_y) - virtual_y) * 65535 /
                                    (virtual_height > 1 ? virtual_height - 1 : 1));
    input.mi.dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    return send_public(identity, input);
}

// The most relative moves rdx_public_move_steps sends in one call (MAX_STEPS in src/mouse.rs).
constexpr uint32_t kMaxMoveSteps = 64;

// Moves the pointer by `count` small relative steps, `steps` holding each one's dx then dy, in
// one SendInput so that no other input comes between them: a held drag in an app that has the
// cursor to itself (issue #785). Each is its own MOUSEEVENTF_MOVE, so "Enhance pointer
// precision" sees small moves, as from a mouse of the host's own, and raw input reports each
// one's counts as given. Outcomes as rdx_public_wheel's: 1 when every step went, 3 when Windows
// refused them while the identity matches, 2 when only some went or the identity changed
// meanwhile, 0 when it no longer matches, -1 for no steps or more than kMaxMoveSteps.
extern "C" int rdx_public_move_steps(const PublicIdentity* identity, const int32_t* steps, uint32_t count) {
    if (!steps || count == 0 || count > kMaxMoveSteps) return -1;
    INPUT inputs[kMaxMoveSteps]{};
    for (uint32_t index = 0; index < count; ++index) {
        inputs[index].type = INPUT_MOUSE;
        inputs[index].mi.dx = static_cast<LONG>(steps[2 * index]);
        inputs[index].mi.dy = static_cast<LONG>(steps[2 * index + 1]);
        inputs[index].mi.dwFlags = MOUSEEVENTF_MOVE;
        inputs[index].mi.dwExtraInfo = kRdxViewerInput;
    }
    if (!public_identity_matches(identity)) return 0;
    const UINT sent = SendInput(count, inputs, sizeof(INPUT));
    if (!sent) return public_identity_matches(identity) ? kPublicRefused : 0;
    return sent == count && public_identity_matches(identity) ? 1 : 2;
}

// 1 while the app in front has the cursor to itself, as a game does that reads the cursor and
// puts it back each frame (issue #785): the cursor is hidden (no CURSOR_SHOWING, or no cursor
// shape; not the suppression Windows itself makes for touch or pen) or clipped (ClipCursor) to
// less than the virtual desktop. 0 while it is free, and also while the identity no longer
// matches or either cannot be read, which the caller takes as a free cursor: input goes as it
// did before this rule.
extern "C" int rdx_public_cursor_captured(const PublicIdentity* identity) {
    if (!public_identity_matches(identity)) return 0;
    CURSORINFO info{};
    info.cbSize = sizeof(info);
    if (!GetCursorInfo(&info)) return 0;
    const bool hidden = !(info.flags & CURSOR_SUPPRESSED) && (!(info.flags & CURSOR_SHOWING) || !info.hCursor);
    bool clipped = false;
    if (!hidden) {
        RECT clip{};
        if (!GetClipCursor(&clip)) return 0;
        const int left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        const int top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        const int width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        const int height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if (width < 1 || height < 1) return 0;
        clipped = clip.left > left || clip.top > top || clip.right < left + width || clip.bottom < top + height;
    }
    return (hidden || clipped) && public_identity_matches(identity) ? 1 : 0;
}

// 1 with the cursor in desktop pixels while the identity still names the shared desktop's
// output, else 0, with nothing written.
extern "C" int rdx_public_cursor(const PublicIdentity* identity, int32_t* x, int32_t* y) {
    if (!x || !y || !public_identity_matches(identity)) return 0;
    POINT cursor{};
    if (!GetCursorPos(&cursor) || !public_identity_matches(identity)) return 0;
    *x = cursor.x;
    *y = cursor.y;
    return 1;
}

// Puts the cursor at `x`, `y` in desktop pixels, which must lie on the output the identity
// names; 1 when it was placed and the identity still matches, else 0. SetCursorPos makes no
// raw input, so a raw-input game sees only the relative movement (probe P-W1 checks this at
// proof time).
extern "C" int rdx_public_place(const PublicIdentity* identity, int32_t x, int32_t y) {
    if (!public_identity_matches(identity)) return 0;
    const RECT bounds{identity->left, identity->top, identity->right, identity->bottom};
    if (!PtInRect(&bounds, POINT{x, y})) return 0;
    if (!SetCursorPos(x, y)) return 0;
    return public_identity_matches(identity) ? 1 : 0;
}

static bool fill_mouse_button(INPUT& input, uint32_t button, bool down) {
    input.type = INPUT_MOUSE;
    switch (button) {
        case 0:
            input.mi.dwFlags = down ? MOUSEEVENTF_LEFTDOWN : MOUSEEVENTF_LEFTUP;
            return true;
        case 1:
            input.mi.dwFlags = down ? MOUSEEVENTF_RIGHTDOWN : MOUSEEVENTF_RIGHTUP;
            return true;
        case 2:
            input.mi.dwFlags = down ? MOUSEEVENTF_MIDDLEDOWN : MOUSEEVENTF_MIDDLEUP;
            return true;
        case 3:
            input.mi.dwFlags = down ? MOUSEEVENTF_XDOWN : MOUSEEVENTF_XUP;
            input.mi.mouseData = XBUTTON1;
            return true;
        case 4:
            input.mi.dwFlags = down ? MOUSEEVENTF_XDOWN : MOUSEEVENTF_XUP;
            input.mi.mouseData = XBUTTON2;
            return true;
        default:
            return false;
    }
}

extern "C" int rdx_public_button(const PublicIdentity* identity, uint32_t button, int down) {
    INPUT input{};
    if (!fill_mouse_button(input, button, down != 0)) return -1;
    if (!identity) return 0;
    if (down) {
        POINT cursor{};
        const RECT bounds{identity->left, identity->top, identity->right, identity->bottom};
        if (!GetCursorPos(&cursor) || !PtInRect(&bounds, cursor)) return 0;
    }
    return send_public(identity, input);
}

extern "C" int rdx_public_key(const PublicIdentity* identity, uint16_t scan, int extended, int down) {
    if (!scan) return -1;
    INPUT input = key_input(scan, extended, down != 0);
    return send_public(identity, input);
}

extern "C" int rdx_public_wheel(const PublicIdentity* identity, int16_t horizontal, int16_t vertical) {
    if (!identity) return 0;
    POINT cursor{};
    const RECT bounds{identity->left, identity->top, identity->right, identity->bottom};
    if (!GetCursorPos(&cursor) || !PtInRect(&bounds, cursor)) return 0;
    INPUT inputs[2]{};
    UINT count = 0;
    if (vertical) {
        inputs[count].type = INPUT_MOUSE;
        inputs[count].mi.dwFlags = MOUSEEVENTF_WHEEL;
        inputs[count++].mi.mouseData = static_cast<DWORD>(static_cast<int32_t>(vertical));
    }
    if (horizontal) {
        inputs[count].type = INPUT_MOUSE;
        inputs[count].mi.dwFlags = MOUSEEVENTF_HWHEEL;
        inputs[count++].mi.mouseData = static_cast<DWORD>(static_cast<int32_t>(horizontal));
    }
    if (!count) return public_identity_matches(identity) ? 1 : 0;
    for (UINT index = 0; index < count; ++index) inputs[index].mi.dwExtraInfo = kRdxViewerInput;
    if (!public_identity_matches(identity)) return 0;
    const UINT sent = SendInput(count, inputs, sizeof(INPUT));
    if (!sent) return public_identity_matches(identity) ? kPublicRefused : 0;
    return sent == count && public_identity_matches(identity) ? 1 : 2;
}

// The integrity level of `process`'s token (its mandatory label RID), or 0 when it cannot be
// read. PROCESS_QUERY_LIMITED_INFORMATION and TOKEN_QUERY are granted across integrity
// levels to the same user, so a host without administrator rights still reads an elevated
// window's process.
DWORD process_integrity(HANDLE process) {
    HANDLE token = nullptr;
    if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return 0;
    DWORD size = 0;
    GetTokenInformation(token, TokenIntegrityLevel, nullptr, 0, &size);
    DWORD integrity = 0;
    if (size >= sizeof(TOKEN_MANDATORY_LABEL)) {
        std::vector<uint8_t> buffer(size);
        auto* label = reinterpret_cast<TOKEN_MANDATORY_LABEL*>(buffer.data());
        if (GetTokenInformation(token, TokenIntegrityLevel, label, size, &size) &&
            IsValidSid(label->Label.Sid) && *GetSidSubAuthorityCount(label->Label.Sid) > 0) {
            const UCHAR last = *GetSidSubAuthorityCount(label->Label.Sid) - 1;
            integrity = *GetSidSubAuthority(label->Label.Sid, last);
        }
    }
    CloseHandle(token);
    return integrity;
}

// 1 when the window input goes to belongs to a process that runs at a higher integrity level
// than this one, which Windows keeps injected input from without failing SendInput (User
// Interface Privilege Isolation); 0 otherwise, or when either level cannot be read. A button
// or wheel event goes to the window under the pointer (`at_pointer`), a key to the foreground
// window. Only counts input, so an answer that was read is kept per window and process and
// read again only when they change; one that could not be read is not kept.
extern "C" int rdx_public_window_above(int at_pointer) {
    static const DWORD own = process_integrity(GetCurrentProcess());
    thread_local HWND last_window = nullptr;
    thread_local DWORD last_process = 0;
    thread_local int last_answer = 0;
    HWND window = nullptr;
    if (at_pointer) {
        POINT cursor{};
        if (GetCursorPos(&cursor)) window = WindowFromPoint(cursor);
    } else {
        window = GetForegroundWindow();
    }
    DWORD process_id = 0;
    if (!window || !GetWindowThreadProcessId(window, &process_id) || !process_id || !own) return 0;
    if (window == last_window && process_id == last_process) return last_answer;
    HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, process_id);
    if (!process) return 0;
    const DWORD integrity = process_integrity(process);
    CloseHandle(process);
    if (!integrity) return 0;
    last_window = window;
    last_process = process_id;
    last_answer = integrity > own ? 1 : 0;
    return last_answer;
}

extern "C" int rdx_test_target_active(void* window) {
    return test_target_active(static_cast<HWND>(window)) ? 1 : 0;
}

extern "C" int rdx_move(void* window, uint16_t x, uint16_t y) {
    INPUT input{};
    input.type = INPUT_MOUSE;
    POINT point{};
    if (!primary_point(x, y, point, input.mi.dx, input.mi.dy)) return 0;
    input.mi.dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    return send_pointer(static_cast<HWND>(window), input, point, 1);
}

extern "C" int rdx_button(void* window, uint32_t button, int down) {
    INPUT input{};
    if (!fill_mouse_button(input, button, down != 0)) return -1;
    return send_at_cursor(static_cast<HWND>(window), input);
}

extern "C" int rdx_release_button(void* window, uint32_t button) {
    INPUT input{};
    if (!fill_mouse_button(input, button, false)) return -1;
    return send_release(static_cast<HWND>(window), input);
}

extern "C" int rdx_key(void* window, uint16_t scan, int extended, int down) {
    if (!scan) return -1;
    INPUT input = key_input(scan, extended, down != 0);
    return send(static_cast<HWND>(window), input);
}

extern "C" int rdx_release_key(void* window, uint16_t scan, int extended) {
    if (!scan) return -1;
    INPUT input = key_input(scan, extended, false);
    return send_release(static_cast<HWND>(window), input);
}

extern "C" int rdx_wheel(void* window, int16_t horizontal, int16_t vertical) {
    HWND target = static_cast<HWND>(window);
    if (vertical) {
        INPUT input{};
        input.type = INPUT_MOUSE;
        input.mi.dwFlags = MOUSEEVENTF_WHEEL;
        input.mi.mouseData = static_cast<DWORD>(static_cast<int32_t>(vertical));
        if (send_at_cursor(target, input) != 1) return 0;
    }
    if (horizontal) {
        INPUT input{};
        input.type = INPUT_MOUSE;
        input.mi.dwFlags = MOUSEEVENTF_HWHEEL;
        input.mi.mouseData = static_cast<DWORD>(static_cast<int32_t>(horizontal));
        if (send_at_cursor(target, input) != 1) return 0;
    }
    return 1;
}
