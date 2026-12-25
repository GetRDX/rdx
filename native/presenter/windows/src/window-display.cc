// The display part of the Windows presenter for a window (rdx_presenter_windows_window_display): the device on the
// adapter that drives the window's monitor, and an opaque flip-model swap chain (FLIP_DISCARD, two buffers,
// frame-latency waitable object with maximum latency 1) as the content of a visual of the shell's composition tree.
//
// Threads. The visual and the composition device are the shell's, so they are touched on the window thread only:
// the swap chain is made and given to the visual when the device is made (`device`), never from the render thread,
// which only resizes, fills and presents it. A swap chain that was never presented shows nothing, so the visual
// stays empty until the first frame. The library never has `device` running beside `resize`, `back_buffer`,
// `present` or `presented`; `wait_frame` may be waiting meanwhile, so it holds its own reference of the chain it
// waits on.
#include <windows.h>

#include <d3d11_1.h>
#include <dcomp.h>
#include <dxgi1_6.h>
#include <wrl/client.h>

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <memory>
#include <mutex>
#include <string>

#include "graphics-device.h"
#include "presenter-core.h"
#include "rdx_presenter_windows.h"

using Microsoft::WRL::ComPtr;

namespace {

// The size of the swap chain before the first picture's is known. Nothing of it is ever presented.
constexpr UINT kInitialSize = 16;

int64_t QpcToUs(int64_t ticks) {
  static const int64_t frequency = [] {
    LARGE_INTEGER value;
    QueryPerformanceFrequency(&value);
    return value.QuadPart;
  }();
  return ticks / frequency * 1'000'000 + ticks % frequency * 1'000'000 / frequency;
}

int32_t StatusOf(HRESULT hr) {
  if (SUCCEEDED(hr)) return RDX_PRESENTER_WINDOWS_OK;
  return rdx_windows::IsDeviceLost(hr) ? RDX_PRESENTER_WINDOWS_DEVICE_LOST : RDX_PRESENTER_WINDOWS_INTERNAL;
}

// One swap chain with its frame-latency waitable object, which is closed with the last reference.
struct Chain {
  ComPtr<IDXGISwapChain1> chain;
  HANDLE waitable = nullptr;
  UINT flags = 0;
  ~Chain() {
    if (waitable) CloseHandle(waitable);
  }
};

struct WindowDisplay {
  HWND window = nullptr;
  DWORD thread = 0;
  int64_t (*now_us)() = nullptr;
  ComPtr<IDCompositionDevice> composition;
  ComPtr<IDCompositionDevice2> composition2;  // when the shell's device answers only this one
  ComPtr<IDCompositionVisual> visual;

  std::mutex mutex;  // the device and the chain: replaced on the window thread, read on the render thread
  rdx_windows::GraphicsDevice graphics;
  std::shared_ptr<Chain> chain;

  HRESULT Commit() { return composition ? composition->Commit() : composition2->Commit(); }

  std::shared_ptr<Chain> CurrentChain() {
    std::lock_guard<std::mutex> guard(mutex);
    return chain;
  }

  static HRESULT MakeChain(const rdx_windows::GraphicsDevice& graphics, std::shared_ptr<Chain>* out) {
    auto made = std::make_shared<Chain>();
    // Composition swap chains cannot use DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.
    made->flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    DXGI_SWAP_CHAIN_DESC1 desc{};
    desc.Width = kInitialSize;
    desc.Height = kInitialSize;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = 2;
    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    desc.Scaling = DXGI_SCALING_STRETCH;
    desc.AlphaMode = DXGI_ALPHA_MODE_IGNORE;  // opaque: nothing of the shell shows through the picture
    desc.Flags = made->flags;
    HRESULT hr = graphics.factory->CreateSwapChainForComposition(graphics.device.Get(), &desc, nullptr, &made->chain);
    if (FAILED(hr)) return hr;
    ComPtr<IDXGISwapChain2> chain2;
    if (FAILED(hr = made->chain.As(&chain2)) || FAILED(hr = chain2->SetMaximumFrameLatency(1))) return hr;
    made->waitable = chain2->GetFrameLatencyWaitableObject();
    *out = std::move(made);
    return S_OK;
  }

  // Window thread. The device the surface is on: the one in use while it works and drives the window, else a new
  // one with a new swap chain, which replaces the old one as the visual's content.
  ID3D11Device* Device() {
    // Only this thread writes `graphics` and `chain`, so it reads them without the lock.
    if (chain && graphics.Drives(window)) {
      graphics.device->AddRef();
      return graphics.device.Get();
    }
    rdx_windows::GraphicsDevice fresh;
    std::shared_ptr<Chain> fresh_chain;
    std::string error;
    if (FAILED(fresh.Create(window, &error)) || FAILED(MakeChain(fresh, &fresh_chain))) return nullptr;
    if (FAILED(visual->SetContent(fresh_chain->chain.Get())) || FAILED(Commit())) return nullptr;
    // What was in use is let go of after the lock.
    rdx_windows::GraphicsDevice old;
    std::shared_ptr<Chain> old_chain;
    {
      std::lock_guard<std::mutex> guard(mutex);
      old = graphics;
      old_chain = chain;
      graphics = fresh;
      chain = fresh_chain;
    }
    fresh.device->AddRef();
    return fresh.device.Get();
  }

  // Render thread.
  int32_t Resize(uint32_t width, uint32_t height) {
    const std::shared_ptr<Chain> current = CurrentChain();
    if (!current || !width || !height) return RDX_PRESENTER_WINDOWS_INVALID_STATE;
    // The buffers' views were released after the last present; flushing lets the context drop its own references.
    graphics.context->Flush();
    return StatusOf(current->chain->ResizeBuffers(2, width, height, DXGI_FORMAT_B8G8R8A8_UNORM, current->flags));
  }

  ID3D11Texture2D* BackBuffer() {
    const std::shared_ptr<Chain> current = CurrentChain();
    ID3D11Texture2D* buffer = nullptr;
    if (!current || FAILED(current->chain->GetBuffer(0, IID_PPV_ARGS(&buffer)))) return nullptr;
    return buffer;
  }

  int32_t Present(uint32_t* present_id) {
    const std::shared_ptr<Chain> current = CurrentChain();
    if (!current) return RDX_PRESENTER_WINDOWS_INVALID_STATE;
    HRESULT hr = current->chain->Present(0, 0u);
    if (SUCCEEDED(hr)) {
      UINT count = 0;
      hr = current->chain->GetLastPresentCount(&count);
      *present_id = count;
    }
    return StatusOf(hr);
  }

  int32_t Presented(uint32_t* present_id, int64_t* glass_us) {
    const std::shared_ptr<Chain> current = CurrentChain();
    DXGI_FRAME_STATISTICS statistics{};
    if (!current || FAILED(current->chain->GetFrameStatistics(&statistics)) || !statistics.SyncQPCTime.QuadPart) return 0;
    LARGE_INTEGER counter;
    QueryPerformanceCounter(&counter);
    // The vertical blank is stamped on the performance counter; the owner's clock is read beside it to carry the
    // stamp over, whatever that clock counts from.
    *present_id = statistics.PresentCount;
    *glass_us = now_us() - (QpcToUs(counter.QuadPart) - QpcToUs(statistics.SyncQPCTime.QuadPart));
    return 1;
  }

  int32_t WaitFrame(uint32_t timeout_ms) {
    const std::shared_ptr<Chain> current = CurrentChain();
    return current && WaitForSingleObject(current->waitable, timeout_ms) == WAIT_OBJECT_0 ? 1 : 0;
  }

  int32_t WaitFrameOrWake(HANDLE wake, uint32_t timeout_ms) {
    const std::shared_ptr<Chain> current = CurrentChain();
    if (!current || !current->waitable) return -1;
    HANDLE handles[2] = {current->waitable, wake};
    const DWORD result = WaitForMultipleObjects(2, handles, FALSE, timeout_ms);
    if (result == WAIT_OBJECT_0) return 1;
    if (result == WAIT_OBJECT_0 + 1) return 2;
    if (result == WAIT_TIMEOUT) return 0;
    return -1;
  }

  uint32_t RefreshHz() const {
    if (!window) return 0;
    const HMONITOR monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
    if (!monitor) return 0;
    MONITORINFOEXW info{};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, &info)) return 0;
    DEVMODEW mode{};
    mode.dmSize = sizeof(mode);
    if (!EnumDisplaySettingsW(info.szDevice, ENUM_CURRENT_SETTINGS, &mode)) return 0;
    return mode.dmDisplayFrequency > 1 ? mode.dmDisplayFrequency : 0;
  }

  // Computes the backing swap-chain size for a picture of (pic_w, pic_h). When the window's
  // client rectangle displays the picture at >= 1.15x upscale, returns the aspect-fitted physical
  // target (capped at 4K / 4096 max edge) so D3D11 EASU+RCAS sharpens text before scanout.
  void TargetSize(uint32_t pic_w, uint32_t pic_h, uint32_t* out_w, uint32_t* out_h) const {
    *out_w = pic_w;
    *out_h = pic_h;
    if (!window || pic_w < 2 || pic_h < 2) return;
    RECT rc{};
    if (!GetClientRect(window, &rc)) return;
    const int cw = rc.right - rc.left;
    const int ch = rc.bottom - rc.top;
    if (cw < 2 || ch < 2) return;
    const double scale = std::min(static_cast<double>(cw) / pic_w, static_cast<double>(ch) / pic_h);
    if (scale < 1.15) return;
    double target_w = std::floor(pic_w * scale);
    double target_h = std::floor(pic_h * scale);
    constexpr double kMaxEdge = 4096.0;
    constexpr double kMaxPixels = 3840.0 * 2160.0;
    if (target_w > kMaxEdge || target_h > kMaxEdge) {
      const double clamp = kMaxEdge / std::max(target_w, target_h);
      target_w *= clamp;
      target_h *= clamp;
    }
    if (target_w * target_h > kMaxPixels) {
      const double clamp = std::sqrt(kMaxPixels / (target_w * target_h));
      target_w *= clamp;
      target_h *= clamp;
    }
    const uint32_t w = std::max(pic_w, static_cast<uint32_t>(target_w) & ~1u);
    const uint32_t h = std::max(pic_h, static_cast<uint32_t>(target_h) & ~1u);
    if (w > pic_w && h > pic_h) {
      *out_w = w;
      *out_h = h;
    }
  }

  int32_t SetScaleMatrix(uint32_t pic_w, uint32_t pic_h, uint32_t surf_w, uint32_t surf_h) {
    const std::shared_ptr<Chain> current = CurrentChain();
    if (!current || !surf_w || !surf_h) return 0;
    ComPtr<IDXGISwapChain2> chain2;
    if (FAILED(current->chain.As(&chain2))) return 0;
    DXGI_MATRIX_3X2_F matrix{};
    matrix._11 = static_cast<float>(pic_w) / static_cast<float>(surf_w);
    matrix._22 = static_cast<float>(pic_h) / static_cast<float>(surf_h);
    return SUCCEEDED(chain2->SetMatrixTransform(&matrix)) ? 1 : 0;
  }
};

WindowDisplay* Of(void* context) { return static_cast<WindowDisplay*>(context); }

void* DeviceFunction(void* context) { return Of(context)->Device(); }
int32_t ResizeFunction(void* context, uint32_t width, uint32_t height) { return Of(context)->Resize(width, height); }
void* BackBufferFunction(void* context) { return Of(context)->BackBuffer(); }
int32_t PresentFunction(void* context, uint32_t* present_id) { return Of(context)->Present(present_id); }
int32_t PresentedFunction(void* context, uint32_t* present_id, int64_t* glass_us) {
  return Of(context)->Presented(present_id, glass_us);
}
int32_t WaitFrameFunction(void* context, uint32_t timeout_ms) { return Of(context)->WaitFrame(timeout_ms); }
int32_t WaitFrameOrWakeFunction(void* context, HANDLE wake, uint32_t timeout_ms) {
  return Of(context)->WaitFrameOrWake(wake, timeout_ms);
}
uint32_t RefreshHzFunction(void* context) { return Of(context)->RefreshHz(); }
void TargetSizeFunction(void* context, uint32_t pic_w, uint32_t pic_h, uint32_t* out_w, uint32_t* out_h) {
  Of(context)->TargetSize(pic_w, pic_h, out_w, out_h);
}
int32_t SetScaleMatrixFunction(void* context, uint32_t pic_w, uint32_t pic_h, uint32_t surf_w, uint32_t surf_h) {
  return Of(context)->SetScaleMatrix(pic_w, pic_h, surf_w, surf_h);
}

void ReleaseFunction(void* context) {
  WindowDisplay* display = Of(context);
  // The visual is the shell's: its content is taken out on the window thread only. From the render thread (a display
  // function that did not return in time) the chain stays the visual's content until the shell lets go of the visual.
  if (GetCurrentThreadId() == display->thread && display->chain) {
    display->visual->SetContent(nullptr);
    display->Commit();
  }
  delete display;
}

}  // namespace

int32_t rdx_presenter_windows_window_display(void* window, void* composition_device, void* visual, int64_t (*now_us)(void),
                                             rdx_presenter_windows_display* out_display) {
  const HWND handle = static_cast<HWND>(window);
  if (!handle || !composition_device || !visual || !now_us || !out_display || !IsWindow(handle))
    return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  if (GetWindowThreadProcessId(handle, nullptr) != GetCurrentThreadId()) return RDX_PRESENTER_WINDOWS_INVALID_STATE;
  auto display = std::make_unique<WindowDisplay>();
  display->window = handle;
  display->thread = GetCurrentThreadId();
  display->now_us = now_us;
  IUnknown* device_unknown = static_cast<IUnknown*>(composition_device);
  if (FAILED(device_unknown->QueryInterface(IID_PPV_ARGS(&display->composition))) &&
      FAILED(device_unknown->QueryInterface(IID_PPV_ARGS(&display->composition2))))
    return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  if (FAILED(static_cast<IUnknown*>(visual)->QueryInterface(IID_PPV_ARGS(&display->visual))))
    return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  rdx_windows::RegisterWindowDisplayHooks(rdx_windows::WindowDisplayHooks{
      &WaitFrameFunction, &WaitFrameOrWakeFunction, &RefreshHzFunction, &TargetSizeFunction, &SetScaleMatrixFunction});
  *out_display = {};
  out_display->struct_size = sizeof(*out_display);
  out_display->context = display.release();
  out_display->device = &DeviceFunction;
  out_display->resize = &ResizeFunction;
  out_display->back_buffer = &BackBufferFunction;
  out_display->present = &PresentFunction;
  out_display->presented = &PresentedFunction;
  out_display->wait_frame = &WaitFrameFunction;
  out_display->release = &ReleaseFunction;
  return RDX_PRESENTER_WINDOWS_OK;
}
