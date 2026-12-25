// What the presenter's portable part holds of the device its display hands it: the device, its immediate context
// and the Media Foundation device manager the decoder is opened on.
#pragma once

#include <windows.h>

#include <d3d10_1.h>
#include <d3d11.h>
#include <mfapi.h>
#include <mfobjects.h>
#include <wrl/client.h>

namespace rdx_windows {

struct DecodeDevice {
  Microsoft::WRL::ComPtr<ID3D11Device> device;
  Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
  Microsoft::WRL::ComPtr<IMFDXGIDeviceManager> manager;

  // Takes its own reference of `given`. The decode and render threads share the immediate context, so the device is
  // made multithread-protected here too, whoever created it.
  HRESULT Adopt(ID3D11Device* given) {
    Reset();
    if (!given) return E_POINTER;
    Microsoft::WRL::ComPtr<ID3D10Multithread> multithread;
    if (SUCCEEDED(given->QueryInterface(IID_PPV_ARGS(&multithread)))) multithread->SetMultithreadProtected(TRUE);
    Microsoft::WRL::ComPtr<IMFDXGIDeviceManager> made;
    UINT token = 0;
    HRESULT hr = MFCreateDXGIDeviceManager(&token, &made);
    if (SUCCEEDED(hr)) hr = made->ResetDevice(given, token);
    if (FAILED(hr)) return hr;
    device = given;
    device->GetImmediateContext(&context);
    manager = made;
    return S_OK;
  }

  void Reset() {
    manager.Reset();
    context.Reset();
    device.Reset();
  }
};

}  // namespace rdx_windows
