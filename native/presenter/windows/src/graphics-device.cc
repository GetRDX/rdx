// See graphics-device.h.
#include "graphics-device.h"

#include <d3d10_1.h>

#include <algorithm>
#include <cstdio>

using Microsoft::WRL::ComPtr;

namespace rdx_windows {

namespace {

std::string Failure(const char* what, HRESULT hr) {
  char text[128];
  snprintf(text, sizeof text, "%s failed: 0x%08lx", what, static_cast<unsigned long>(hr));
  return text;
}

LONG Overlap(const RECT& a, const RECT& b) {
  const LONG width = std::min(a.right, b.right) - std::max(a.left, b.left);
  const LONG height = std::min(a.bottom, b.bottom) - std::max(a.top, b.top);
  return width > 0 && height > 0 ? width * height : 0;
}

// The adapter with the output that covers most of the window, or null for the default adapter.
ComPtr<IDXGIAdapter1> AdapterFor(IDXGIFactory1* factory, HWND window) {
  RECT bounds{};
  GetWindowRect(window, &bounds);
  ComPtr<IDXGIAdapter1> best;
  LONG best_area = -1;
  ComPtr<IDXGIAdapter1> adapter;
  for (UINT a = 0; SUCCEEDED(factory->EnumAdapters1(a, &adapter)); ++a, adapter.Reset()) {
    ComPtr<IDXGIOutput> output;
    for (UINT o = 0; SUCCEEDED(adapter->EnumOutputs(o, &output)); ++o, output.Reset()) {
      DXGI_OUTPUT_DESC desc{};
      if (FAILED(output->GetDesc(&desc)) || !desc.AttachedToDesktop) continue;
      const LONG area = Overlap(bounds, desc.DesktopCoordinates);
      if (area > best_area) {
        best_area = area;
        best = adapter;
      }
    }
  }
  return best;
}

}  // namespace

HRESULT GraphicsDevice::Create(HWND window, std::string* error) {
  ComPtr<IDXGIFactory2> dxgi_factory;
  HRESULT hr = CreateDXGIFactory2(0, IID_PPV_ARGS(&dxgi_factory));
  if (FAILED(hr)) return *error = Failure("CreateDXGIFactory2", hr), hr;
  ComPtr<IDXGIAdapter1> chosen = AdapterFor(dxgi_factory.Get(), window);
  const D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
  hr = D3D11CreateDevice(chosen.Get(), chosen ? D3D_DRIVER_TYPE_UNKNOWN : D3D_DRIVER_TYPE_HARDWARE, nullptr,
                         D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, levels, 2,
                         D3D11_SDK_VERSION, &device, nullptr, &context);
  if (FAILED(hr)) return *error = Failure("D3D11CreateDevice", hr), hr;
  // The decode and render threads share the immediate context.
  ComPtr<ID3D10Multithread> multithread;
  if (SUCCEEDED(device.As(&multithread))) multithread->SetMultithreadProtected(TRUE);
  ComPtr<IDXGIDevice> dxgi_device;
  ComPtr<IDXGIAdapter> device_adapter;
  if (FAILED(hr = device.As(&dxgi_device)) || FAILED(hr = dxgi_device->GetAdapter(&device_adapter)) ||
      FAILED(hr = device_adapter->GetParent(IID_PPV_ARGS(&factory))))
    return *error = Failure("DXGI factory", hr), hr;
  DXGI_ADAPTER_DESC adapter_desc{};
  if (FAILED(hr = device_adapter->GetDesc(&adapter_desc))) return *error = Failure("adapter description", hr), hr;
  adapter = adapter_desc.AdapterLuid;
  ComPtr<IDXGIFactory5> factory5;
  BOOL allow_tearing = FALSE;
  if (SUCCEEDED(factory.As(&factory5)) &&
      SUCCEEDED(factory5->CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING, &allow_tearing, sizeof allow_tearing)))
    tearing = allow_tearing == TRUE;
  return S_OK;
}

bool GraphicsDevice::Drives(HWND window) const {
  if (!device || device->GetDeviceRemovedReason() != S_OK) return false;
  // A factory made before the monitors changed still lists the old ones: ask a new one.
  ComPtr<IDXGIFactory2> current;
  if (FAILED(CreateDXGIFactory2(0, IID_PPV_ARGS(&current)))) return true;
  const ComPtr<IDXGIAdapter1> chosen = AdapterFor(current.Get(), window);
  DXGI_ADAPTER_DESC1 desc{};
  // No output shows the window (it is minimized, or no monitor is attached): nothing says the device should change.
  if (!chosen || FAILED(chosen->GetDesc1(&desc))) return true;
  return desc.AdapterLuid.LowPart == adapter.LowPart && desc.AdapterLuid.HighPart == adapter.HighPart;
}

}  // namespace rdx_windows
