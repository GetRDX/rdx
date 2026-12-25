// One application's window captured by itself (the app-stream design; docs/direct.md §21.16):
// Windows.Graphics.Capture of one top-level window, as a Mac's ScreenCaptureKit captures one
// application's windows. The picture is the window's own visual as DWM holds it, so no pixel of
// another application's window, of the desktop or of another output is in it, whatever lies in
// front of the window. src/app_window/capture.rs wraps it.
//
// Each picture is copied, on the GPU, into a texture of the window's size that the capture owns,
// and handed to the Direct encoder (rdx_win_encoder_submit_texture) while one is attached and the
// picture is not held. The frame pool is free threaded: its pictures arrive on a thread of the
// system's pool, and everything they touch is under the capture's lock, which closing takes too, so
// once rdx_window_capture_close returns no picture reaches an encoder. Nothing here logs a name or
// a title.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <combaseapi.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <roapi.h>
#include <winstring.h>
#include <wrl/client.h>
#include <wrl/event.h>
#include <wrl/implements.h>
#include <wrl/wrappers/corewrappers.h>
#include <windows.foundation.h>
#include <windows.graphics.capture.h>
#include <windows.graphics.directx.direct3d11.interop.h>
#include <Windows.Graphics.Capture.Interop.h>
#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>

#include "direct_encoder.h"

using Microsoft::WRL::Callback;
using Microsoft::WRL::ClassicCom;
using Microsoft::WRL::ComPtr;
using Microsoft::WRL::FtmBase;
using Microsoft::WRL::Implements;
using Microsoft::WRL::RuntimeClassFlags;
using Microsoft::WRL::Wrappers::HStringReference;
namespace capture = ABI::Windows::Graphics::Capture;
namespace foundation = ABI::Windows::Foundation;
namespace direct3d = ABI::Windows::Graphics::DirectX::Direct3D11;
using ABI::Windows::Graphics::SizeInt32;

namespace {
enum : int32_t { kOpened = 0, kUnsupported = 1, kFailed = 2 };
// rdx_window_capture_status's flags.
constexpr uint32_t kStatusClosed = 1u << 0;
constexpr uint32_t kStatusFailed = 1u << 1;
constexpr uint32_t kStatusShowsOwned = 1u << 2;
// The frame pool's buffers: one being drawn, one being read.
constexpr int32_t kBuffers = 2;
// The encoder's bounds on a texture's edges (rdx_win_encoder_submit_texture).
constexpr int32_t kMinEdge = 2;
constexpr int32_t kMaxEdge = 8192;
constexpr auto kPixelFormat = ABI::Windows::Graphics::DirectX::DirectXPixelFormat_B8G8R8A8UIntNormalized;

// `NativeStatus` in capture.rs.
struct CaptureStatus {
    uint32_t width;
    uint32_t height;
    uint64_t frames;
    uint32_t flags;
};
static_assert(sizeof(CaptureStatus) == 24, "matches NativeStatus");

using FrameHandler = foundation::ITypedEventHandler<capture::Direct3D11CaptureFramePool*, IInspectable*>;
using ClosedHandler = foundation::ITypedEventHandler<capture::GraphicsCaptureItem*, IInspectable*>;

// Windows Runtime calls need the process's multithreaded apartment, which this keeps for the
// process's life, so no thread has to join one or leave it.
bool has_apartment() {
    static const bool has = [] {
        CO_MTA_USAGE_COOKIE cookie{};
        return SUCCEEDED(CoIncrementMTAUsage(&cookie));
    }();
    return has;
}

template <typename Factory, size_t Length>
HRESULT factory_of(const wchar_t (&name)[Length], ComPtr<Factory>& out) {
    return RoGetActivationFactory(HStringReference(name).Get(), IID_PPV_ARGS(&out));
}

// Whether this Windows captures one window by itself: Windows.Graphics.Capture is there and
// supported (Windows 10 1903 and later), it makes an item of a window, and its frame pool can run
// free threaded.
bool is_supported() {
    if (!has_apartment()) return false;
    ComPtr<capture::IGraphicsCaptureSessionStatics> sessions;
    boolean is_supported = false;
    if (FAILED(factory_of(RuntimeClass_Windows_Graphics_Capture_GraphicsCaptureSession, sessions)) ||
        FAILED(sessions->IsSupported(&is_supported)) || !is_supported) {
        return false;
    }
    ComPtr<IGraphicsCaptureItemInterop> items;
    ComPtr<capture::IDirect3D11CaptureFramePoolStatics2> pools;
    return SUCCEEDED(factory_of(RuntimeClass_Windows_Graphics_Capture_GraphicsCaptureItem, items)) &&
           SUCCEEDED(factory_of(RuntimeClass_Windows_Graphics_Capture_Direct3D11CaptureFramePool, pools));
}

struct Capture {
    std::mutex lock;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<direct3d::IDirect3DDevice> runtime_device;
    ComPtr<capture::IGraphicsCaptureItem> item;
    ComPtr<capture::IDirect3D11CaptureFramePool> pool;
    ComPtr<capture::IGraphicsCaptureSession> session;
    EventRegistrationToken arrived{};
    EventRegistrationToken closed{};
    // Under `lock`: the size the pool was made for; the newest picture copied out of it, its size
    // and when it came; the encoder that takes pictures and whether they are held from it; whether
    // the pointer is drawn into them (-1 before it is set); and whether the capture was closed.
    SizeInt32 pool_size{};
    ComPtr<ID3D11Texture2D> latest;
    uint32_t width = 0;
    uint32_t height = 0;
    int64_t latest_us = 0;
    void* encoder = nullptr;
    bool is_held = true;
    int32_t draws_cursor = -1;
    bool is_stopped = false;
    // Read without the lock.
    std::atomic<uint64_t> frames{0};
    std::atomic<bool> is_item_closed{false};
    std::atomic<bool> has_failed{false};
    // Windows took in the target's own windows (IncludeSecondaryWindows, Windows 11 24H2 and
    // later). False whenever that cannot be told.
    bool shows_owned = false;
};

// The newest picture to the encoder, unless none is attached or pictures are held. Under `lock`.
// Any failure from `submit_texture` (such as a GPU TDR / removed device) marks capture failed so
// the host tears down and recovers instead of stalling silently.
void hand_on(Capture& capture) {
    if (!capture.encoder || capture.is_held || !capture.latest) return;
    if (rdx_win_encoder_submit_texture(capture.encoder, capture.latest.Get(), capture.latest_us) !=
        rdx_win_enc::kOk) {
        capture.has_failed = true;
    }
}

// `latest`, made anew when the picture has another size. Under `lock`.
bool ensure_latest(Capture& capture, uint32_t width, uint32_t height) {
    if (capture.latest && capture.width == width && capture.height == height) return true;
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    capture.latest.Reset();
    capture.width = capture.height = 0;
    if (FAILED(capture.device->CreateTexture2D(&desc, nullptr, &capture.latest))) return false;
    capture.width = width;
    capture.height = height;
    return true;
}

// The window's picture in a frame: its content, which lies at the top-left of the frame's texture.
// The pool is made anew for a window of another size, so the next frame holds all of it.
// Called under `capture.lock` with `!capture.is_stopped`.
void take_frame(Capture& capture, capture::IDirect3D11CaptureFrame* frame) {
    SizeInt32 size{};
    ComPtr<direct3d::IDirect3DSurface> surface;
    ComPtr<::Windows::Graphics::DirectX::Direct3D11::IDirect3DDxgiInterfaceAccess> access;
    ComPtr<ID3D11Texture2D> texture;
    if (FAILED(frame->get_ContentSize(&size)) || FAILED(frame->get_Surface(&surface)) ||
        FAILED(surface.As(&access)) || FAILED(access->GetInterface(IID_PPV_ARGS(&texture)))) {
        if (capture.device && FAILED(capture.device->GetDeviceRemovedReason())) {
            capture.has_failed = true;
        }
        return;
    }
    // A minimised or oversized window can report bounds outside what the encoder accepts; validate
    // before Recreate so an out-of-range size never fails pool recreation and kills capture.
    if (size.Width < kMinEdge || size.Height < kMinEdge || size.Width > kMaxEdge || size.Height > kMaxEdge) {
        return;
    }
    const bool is_resized = size.Width != capture.pool_size.Width || size.Height != capture.pool_size.Height;
    if (is_resized) {
        if (FAILED(capture.pool->Recreate(capture.runtime_device.Get(), kPixelFormat, kBuffers, size))) {
            capture.has_failed = true;
            return;
        }
        capture.pool_size = size;
    }
    D3D11_TEXTURE2D_DESC desc{};
    texture->GetDesc(&desc);
    const int32_t width = static_cast<int32_t>(std::min<int64_t>(size.Width, desc.Width));
    const int32_t height = static_cast<int32_t>(std::min<int64_t>(size.Height, desc.Height));
    if (width < kMinEdge || height < kMinEdge || width > kMaxEdge || height > kMaxEdge) return;
    if (!ensure_latest(capture, static_cast<uint32_t>(width), static_cast<uint32_t>(height))) {
        capture.has_failed = true;
        return;
    }
    const D3D11_BOX box{0, 0, 0, static_cast<UINT>(width), static_cast<UINT>(height), 1};
    capture.context->CopySubresourceRegion(capture.latest.Get(), 0, 0, 0, 0, texture.Get(), 0, &box);
    if (capture.device && FAILED(capture.device->GetDeviceRemovedReason())) {
        capture.has_failed = true;
        return;
    }
    capture.latest_us = rdx_win_host_time_us();
    ++capture.frames;
    hand_on(capture);
}

// Synchronizes `TryGetNextFrame` and `Recreate` against `stop()`'s `IClosable::Close()` via
// `capture.lock` so neither can run concurrently with closing the pool or session.
void on_frame(Capture& capture) {
    std::lock_guard<std::mutex> guard(capture.lock);
    if (capture.is_stopped || !capture.pool) return;
    ComPtr<capture::IDirect3D11CaptureFrame> frame;
    const HRESULT hr = capture.pool->TryGetNextFrame(&frame);
    if (SUCCEEDED(hr) && frame) {
        take_frame(capture, frame.Get());
    } else if (capture.device && FAILED(capture.device->GetDeviceRemovedReason())) {
        capture.has_failed = true;
    }
}

// The adapter that drives the primary display, matching Desktop Duplication and DirectEncoder.
ComPtr<IDXGIAdapter1> primary_adapter() {
    ComPtr<IDXGIFactory1> factory;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return nullptr;
    for (UINT ai = 0; ai < 32; ++ai) {
        ComPtr<IDXGIAdapter1> adapter;
        if (factory->EnumAdapters1(ai, &adapter) != S_OK) break;
        for (UINT oi = 0; oi < 32; ++oi) {
            ComPtr<IDXGIOutput> output;
            if (adapter->EnumOutputs(oi, &output) != S_OK) break;
            DXGI_OUTPUT_DESC desc{};
            MONITORINFO info{};
            info.cbSize = sizeof(info);
            if (SUCCEEDED(output->GetDesc(&desc)) && desc.AttachedToDesktop &&
                GetMonitorInfoW(desc.Monitor, &info) && (info.dwFlags & MONITORINFOF_PRIMARY)) {
                return adapter;
            }
        }
    }
    return nullptr;
}

// The capture's own device, on the primary monitor's adapter (matching Desktop Duplication and
// DirectEncoder), falling back to the default hardware adapter only if no primary adapter is
// enumerated.
bool make_device(Capture& capture) {
    D3D_FEATURE_LEVEL level{};
    HRESULT result = E_FAIL;
    const ComPtr<IDXGIAdapter1> adapter = primary_adapter();
    if (adapter) {
        result = D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                   D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                   nullptr, 0, D3D11_SDK_VERSION, &capture.device, &level, &capture.context);
        if (FAILED(result)) {
            result = D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                       D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION,
                                       &capture.device, &level, &capture.context);
        }
    }
    if (FAILED(result)) {
        result = D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
                                   D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                   nullptr, 0, D3D11_SDK_VERSION, &capture.device, &level, &capture.context);
        if (FAILED(result)) {
            result = D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
                                       D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION,
                                       &capture.device, &level, &capture.context);
        }
    }
    if (FAILED(result)) return false;
    // The encoder's thread may share this device in same-device fallback mode.
    ComPtr<ID3D11Multithread> multithread;
    if (SUCCEEDED(capture.device.As(&multithread))) multithread->SetMultithreadProtected(TRUE);
    ComPtr<IDXGIDevice> dxgi;
    ComPtr<IInspectable> inspectable;
    return SUCCEEDED(capture.device.As(&dxgi)) &&
           SUCCEEDED(CreateDirect3D11DeviceFromDXGIDevice(dxgi.Get(), &inspectable)) &&
           SUCCEEDED(inspectable.As(&capture.runtime_device));
}

// Asks, once, that captures carry no border, which Windows grants a desktop program without asking
// anyone; the answer is not awaited. A session whose border Windows still requires keeps it.
void ask_borderless() {
    static std::once_flag asked;
    std::call_once(asked, [] {
        ComPtr<capture::IGraphicsCaptureAccessStatics> access;
        if (FAILED(factory_of(RuntimeClass_Windows_Graphics_Capture_GraphicsCaptureAccess, access))) return;
        ComPtr<__FIAsyncOperation_1_Windows__CSecurity__CAuthorization__CAppCapabilityAccess__CAppCapabilityAccessStatus>
            operation;
        access->RequestAccessAsync(capture::GraphicsCaptureAccessKind_Borderless, &operation);
    });
}

// What the session leaves out where this Windows lets it: the yellow border; and windows the target
// owns are taken in (dialogs and popups of its own, on Windows versions that can). Whether they are
// is what Windows says back, read again; any failure on the way says they are not.
void shape_session(Capture& capture) {
    capture::IGraphicsCaptureSession* session = capture.session.Get();
    ComPtr<capture::IGraphicsCaptureSession3> bordered;
    if (SUCCEEDED(session->QueryInterface(IID_PPV_ARGS(&bordered)))) {
        ask_borderless();
        bordered->put_IsBorderRequired(false);
    }
    ComPtr<capture::IGraphicsCaptureSession6> secondary;
    boolean is_included = false;
    capture.shows_owned = SUCCEEDED(session->QueryInterface(IID_PPV_ARGS(&secondary))) &&
                          SUCCEEDED(secondary->put_IncludeSecondaryWindows(true)) &&
                          SUCCEEDED(secondary->get_IncludeSecondaryWindows(&is_included)) && is_included;
}

bool make_item(Capture& capture, HWND window) {
    ComPtr<IGraphicsCaptureItemInterop> items;
    return SUCCEEDED(factory_of(RuntimeClass_Windows_Graphics_Capture_GraphicsCaptureItem, items)) &&
           SUCCEEDED(items->CreateForWindow(window, IID_PPV_ARGS(&capture.item)));
}

bool make_pool(Capture& capture) {
    ComPtr<capture::IDirect3D11CaptureFramePoolStatics2> pools;
    SizeInt32 size{};
    if (FAILED(capture.item->get_Size(&size)) || size.Width <= 0 || size.Height <= 0 ||
        FAILED(factory_of(RuntimeClass_Windows_Graphics_Capture_Direct3D11CaptureFramePool, pools)) ||
        FAILED(pools->CreateFreeThreaded(capture.runtime_device.Get(), kPixelFormat, kBuffers, size, &capture.pool)) ||
        FAILED(capture.pool->CreateCaptureSession(capture.item.Get(), &capture.session))) {
        return false;
    }
    capture.pool_size = size;
    return true;
}

// The pool's pictures and the item's end, each to a capture that is still there.
bool listen(const std::shared_ptr<Capture>& shared) {
    std::weak_ptr<Capture> weak = shared;
    auto arrived = Callback<Implements<RuntimeClassFlags<ClassicCom>, FrameHandler, FtmBase>>(
        [weak](capture::IDirect3D11CaptureFramePool*, IInspectable*) -> HRESULT {
            if (auto capture = weak.lock()) on_frame(*capture);
            return S_OK;
        });
    auto closed = Callback<Implements<RuntimeClassFlags<ClassicCom>, ClosedHandler, FtmBase>>(
        [weak](capture::IGraphicsCaptureItem*, IInspectable*) -> HRESULT {
            if (auto capture = weak.lock()) capture->is_item_closed = true;
            return S_OK;
        });
    return arrived && closed && SUCCEEDED(shared->pool->add_FrameArrived(arrived.Get(), &shared->arrived)) &&
           SUCCEEDED(shared->item->add_Closed(closed.Get(), &shared->closed));
}

// Stops the capture: no picture reaches an encoder once this returns, and no `TryGetNextFrame`,
// `Recreate`, or `put_IsCursorCaptureEnabled` call can race with `IClosable::Close()`.
// Event removal and `Close()` run outside `capture.lock` after `is_stopped` is published under it,
// so any late callback immediately observes `is_stopped` without deadlocking against `Close()`.
void stop(Capture& capture) {
    EventRegistrationToken arrived{};
    EventRegistrationToken closed{};
    {
        std::lock_guard<std::mutex> guard(capture.lock);
        capture.is_stopped = true;
        capture.encoder = nullptr;
        arrived = capture.arrived;
        capture.arrived = {};
        closed = capture.closed;
        capture.closed = {};
    }
    if (capture.pool && arrived.value) capture.pool->remove_FrameArrived(arrived);
    if (capture.item && closed.value) capture.item->remove_Closed(closed);
    for (IUnknown* object : {static_cast<IUnknown*>(capture.session.Get()), static_cast<IUnknown*>(capture.pool.Get())}) {
        ComPtr<foundation::IClosable> closable;
        if (object && SUCCEEDED(object->QueryInterface(IID_PPV_ARGS(&closable)))) closable->Close();
    }
}

std::shared_ptr<Capture>* box_of(void* capture) { return static_cast<std::shared_ptr<Capture>*>(capture); }
}  // namespace

extern "C" int32_t rdx_window_capture_supported() { return is_supported() ? 1 : 0; }

// Starts capturing the window `handle` into a capture written to `out`: 0 when it runs, 1 when this
// Windows cannot capture a window by itself, 2 when this window could not be captured (gone, or the
// GPU refused). No picture goes anywhere until an encoder is attached and pictures are no longer held.
extern "C" int32_t rdx_window_capture_open(uint64_t handle, void** out) {
    if (!out) return kFailed;
    *out = nullptr;
    if (!is_supported()) return kUnsupported;
    HWND window = reinterpret_cast<HWND>(static_cast<uintptr_t>(handle));
    if (!IsWindow(window)) return kFailed;
    auto shared = std::make_shared<Capture>();
    if (!make_device(*shared) || !make_item(*shared, window) || !make_pool(*shared)) return kFailed;
    shape_session(*shared);
    if (!listen(shared) || FAILED(shared->session->StartCapture())) {
        stop(*shared);
        return kFailed;
    }
    *out = new std::shared_ptr<Capture>(std::move(shared));
    return kOpened;
}

extern "C" void rdx_window_capture_close(void* capture) {
    if (!capture) return;
    std::shared_ptr<Capture>* box = box_of(capture);
    stop(**box);
    delete box;
}

// The encoder that takes the window's pictures from now on, nullptr for none. One attached gets the
// newest picture at once, so it can begin with a key frame of a window that does not change.
extern "C" void rdx_window_capture_attach(void* capture, void* encoder) {
    if (!capture) return;
    Capture& shared = **box_of(capture);
    std::lock_guard<std::mutex> guard(shared.lock);
    if (shared.is_stopped || shared.encoder == encoder) return;
    shared.encoder = encoder;
    hand_on(shared);
}

// Whether the encoder is given no picture (a window minimised, cloaked or unreadable). Released, it
// gets the newest one at once.
extern "C" void rdx_window_capture_set_hold(void* capture, int32_t is_held) {
    if (!capture) return;
    Capture& shared = **box_of(capture);
    std::lock_guard<std::mutex> guard(shared.lock);
    if (shared.is_stopped || shared.is_held == (is_held != 0)) return;
    shared.is_held = is_held != 0;
    hand_on(shared);
}

// Whether the pointer is drawn into the pictures, on Windows versions that can leave it out.
extern "C" void rdx_window_capture_set_cursor(void* capture, int32_t draws) {
    if (!capture) return;
    Capture& shared = **box_of(capture);
    const int32_t wanted = draws != 0 ? 1 : 0;
    std::lock_guard<std::mutex> guard(shared.lock);
    if (shared.is_stopped || shared.draws_cursor == wanted || !shared.session) return;
    ComPtr<capture::IGraphicsCaptureSession2> cursor;
    if (SUCCEEDED(shared.session.As(&cursor)) &&
        SUCCEEDED(cursor->put_IsCursorCaptureEnabled(wanted != 0))) {
        shared.draws_cursor = wanted;
    }
}

extern "C" void rdx_window_capture_status(void* capture, CaptureStatus* out) {
    if (!out) return;
    *out = CaptureStatus{};
    if (!capture) return;
    Capture& shared = **box_of(capture);
    {
        std::lock_guard<std::mutex> guard(shared.lock);
        out->width = shared.width;
        out->height = shared.height;
    }
    out->frames = shared.frames;
    out->flags = (shared.is_item_closed ? kStatusClosed : 0) | (shared.has_failed ? kStatusFailed : 0) |
                 (shared.shows_owned ? kStatusShowsOwned : 0);
}
