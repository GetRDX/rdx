// Media Foundation entry points, resolved at run time from System32 instead of imported.
// Windows N editions have no mfplat.dll without the Media Feature Pack; a host that imported it
// would not start at all there. Resolved this way, such a host starts, reports no Direct media
// encoder and keeps its WebRTC video (docs/direct.md section 8.6).
#pragma once
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>

namespace rdx_mf {

// Returned by every call when Media Foundation is absent.
constexpr HRESULT kMissing = HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND);

struct Api {
    decltype(&::MFStartup) startup = nullptr;
    decltype(&::MFShutdown) shutdown = nullptr;
    decltype(&::MFTEnumEx) enum_transforms = nullptr;
    decltype(&::MFCreateMediaType) create_media_type = nullptr;
    decltype(&::MFCreateSample) create_sample = nullptr;
    decltype(&::MFCreateMemoryBuffer) create_memory_buffer = nullptr;
    decltype(&::MFCreateDXGIDeviceManager) create_dxgi_device_manager = nullptr;
    decltype(&::MFCreateDXGISurfaceBuffer) create_dxgi_surface_buffer = nullptr;
};

template <typename Function>
bool resolve(HMODULE module, const char* name, Function& out) {
    out = reinterpret_cast<Function>(reinterpret_cast<void*>(GetProcAddress(module, name)));
    return out != nullptr;
}

// Resolved once per process; null when mfplat.dll or any entry point is missing. The module
// stays loaded for the life of the process.
inline const Api* api() {
    static const Api* const resolved = []() -> const Api* {
        static Api table;
        HMODULE module = LoadLibraryExW(L"mfplat.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!module) return nullptr;
        const bool complete = resolve(module, "MFStartup", table.startup) &&
                              resolve(module, "MFShutdown", table.shutdown) &&
                              resolve(module, "MFTEnumEx", table.enum_transforms) &&
                              resolve(module, "MFCreateMediaType", table.create_media_type) &&
                              resolve(module, "MFCreateSample", table.create_sample) &&
                              resolve(module, "MFCreateMemoryBuffer", table.create_memory_buffer) &&
                              resolve(module, "MFCreateDXGIDeviceManager", table.create_dxgi_device_manager) &&
                              resolve(module, "MFCreateDXGISurfaceBuffer", table.create_dxgi_surface_buffer);
        return complete ? &table : nullptr;
    }();
    return resolved;
}

inline HRESULT Startup() {
    const Api* mf = api();
    return mf ? mf->startup(MF_VERSION, MFSTARTUP_NOSOCKET) : kMissing;
}

inline void Shutdown() {
    if (const Api* mf = api()) mf->shutdown();
}

inline HRESULT TEnumEx(GUID category, UINT32 flags, const MFT_REGISTER_TYPE_INFO* input,
                       const MFT_REGISTER_TYPE_INFO* output, IMFActivate*** activates, UINT32* count) {
    const Api* mf = api();
    return mf ? mf->enum_transforms(category, flags, input, output, activates, count) : kMissing;
}

inline HRESULT CreateMediaType(IMFMediaType** type) {
    const Api* mf = api();
    return mf ? mf->create_media_type(type) : kMissing;
}

inline HRESULT CreateSample(IMFSample** sample) {
    const Api* mf = api();
    return mf ? mf->create_sample(sample) : kMissing;
}

inline HRESULT CreateMemoryBuffer(DWORD length, IMFMediaBuffer** buffer) {
    const Api* mf = api();
    return mf ? mf->create_memory_buffer(length, buffer) : kMissing;
}

inline HRESULT CreateDXGIDeviceManager(UINT* token, IMFDXGIDeviceManager** manager) {
    const Api* mf = api();
    return mf ? mf->create_dxgi_device_manager(token, manager) : kMissing;
}

inline HRESULT CreateDXGISurfaceBuffer(REFIID riid, IUnknown* surface, UINT subresource, BOOL bottom_up,
                                       IMFMediaBuffer** buffer) {
    const Api* mf = api();
    return mf ? mf->create_dxgi_surface_buffer(riid, surface, subresource, bottom_up, buffer) : kMissing;
}

}  // namespace rdx_mf
