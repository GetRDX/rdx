// The device of the Windows presenter's display part (docs/direct.md §9.5): one D3D11 device with video support on
// the adapter that drives the window's monitor. The decoder, the video processor and the swap chain all live on it.
#pragma once

#include <windows.h>

#include <d3d11_1.h>
#include <dxgi1_6.h>
#include <wrl/client.h>

#include <string>

namespace rdx_windows {

struct GraphicsDevice {
  Microsoft::WRL::ComPtr<ID3D11Device> device;
  Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
  Microsoft::WRL::ComPtr<IDXGIFactory2> factory;
  LUID adapter{};  // of the adapter the device was made on
  bool tearing = false;

  // A video-capable, multithread-protected device on the adapter whose output shows most of `window`.
  HRESULT Create(HWND window, std::string* error);
  // True while the device works and its adapter is still the one that shows most of `window`.
  bool Drives(HWND window) const;
};

// True for the results Direct3D and DXGI give once a device is gone.
inline bool IsDeviceLost(HRESULT hr) {
  return hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET || hr == DXGI_ERROR_DEVICE_HUNG ||
         hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR;
}

}  // namespace rdx_windows
