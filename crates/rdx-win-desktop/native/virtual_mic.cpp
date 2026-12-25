// Windows host preliminary virtual microphone native bridge:
//   - Primary ACX driver (`rdx_virtmic.sys`) discovery & METHOD_BUFFERED IOCTL client speaking
//     the exact frozen ABI in `native/windows/virtmic/public_ioctl.h`.
//   - Interim opt-in BYO VB-Cable WASAPI shared event-driven render client (`CABLE Input`,
//     automatically excluded from `audio_loopback.cpp` via PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE).
//   - Read-only Core Audio endpoint enumeration & default-endpoint query for probe/guard/journal.
//   - Best-effort COM `IPolicyConfig::SetDefaultEndpoint` (vtable slot 13) for default recording switch.
//
// PE Import Allowlist invariant (`scripts/windows_component_archive.mjs:13-21`):
// `cfgmgr32.dll`, `mmdevapi.dll`, `avrt.dll`, and `ole32.dll` are ALL loaded dynamically via
// `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` (matching `audio_loopback.cpp:60-83`) so
// zero disallowed DLL imports are added to `rdx-host.exe`.

#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <winioctl.h>
#include <mmreg.h>
#include <audioclient.h>
#include <mmdeviceapi.h>
#include <propsys.h>
#include <wrl/client.h>

#include <atomic>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <new>
#include <string>
#include <utility>
#include <vector>

#include <initguid.h>
#include "../../../native/windows/virtmic/public_ioctl.h"

using Microsoft::WRL::ComPtr;

namespace {

// `cfgmgr32.dll` constants (avoiding static `<cfgmgr32.h>` import library dependency).
using ConfigRet = DWORD;
constexpr ConfigRet kCrSuccess = 0x00000000;
constexpr ConfigRet kCrBufferSmall = 0x0000001a;
constexpr ULONG kCmGetDeviceInterfaceListPresent = 0x00000000;

using CmGetDeviceInterfaceListSizeWFn =
    ConfigRet(WINAPI *)(PULONG pulLen, LPGUID interfaceClassGuid, LPCWSTR pszDeviceID, ULONG ulFlags);
using CmGetDeviceInterfaceListWFn = ConfigRet(WINAPI *)(
    LPGUID interfaceClassGuid,
    LPCWSTR pszDeviceID,
    LPWSTR buffer,
    ULONG bufferLen,
    ULONG ulFlags
);

// `avrt.dll` MMCSS function signatures.
using AvSetMmThreadCharacteristicsWFn = HANDLE(WINAPI *)(LPCWSTR taskName, LPDWORD taskIndex);
using AvRevertMmThreadCharacteristicsFn = BOOL(WINAPI *)(HANDLE avrtHandle);

// `ole32.dll` COM function signatures (resolved dynamically from System32).
using CoInitializeExFn = HRESULT(WINAPI *)(LPVOID pvReserved, DWORD dwCoInit);
using CoUninitializeFn = void(WINAPI *)();
using CoCreateInstanceFn = HRESULT(WINAPI *)(
    REFCLSID rclsid,
    LPUNKNOWN pUnkOuter,
    DWORD dwClsContext,
    REFIID riid,
    LPVOID *ppv
);
using CoTaskMemFreeFn = void(WINAPI *)(LPVOID pv);
using PropVariantClearFn = HRESULT(WINAPI *)(PROPVARIANT *pvar);

template <typename Fn>
Fn resolve_system32(const wchar_t *library, const char *symbol) {
    HMODULE mod = LoadLibraryExW(library, nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!mod) {
        return nullptr;
    }
    return reinterpret_cast<Fn>(reinterpret_cast<void *>(GetProcAddress(mod, symbol)));
}

CmGetDeviceInterfaceListSizeWFn cm_get_list_size_fn() {
    static const auto fn = resolve_system32<CmGetDeviceInterfaceListSizeWFn>(
        L"cfgmgr32.dll", "CM_Get_Device_Interface_List_SizeW");
    return fn;
}

CmGetDeviceInterfaceListWFn cm_get_list_fn() {
    static const auto fn = resolve_system32<CmGetDeviceInterfaceListWFn>(
        L"cfgmgr32.dll", "CM_Get_Device_Interface_ListW");
    return fn;
}

bool ensure_mmdevapi_loaded() {
    static const HMODULE mod =
        LoadLibraryExW(L"mmdevapi.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    return mod != nullptr;
}

AvSetMmThreadCharacteristicsWFn av_set_mmcss_fn() {
    static const auto fn = resolve_system32<AvSetMmThreadCharacteristicsWFn>(
        L"avrt.dll", "AvSetMmThreadCharacteristicsW");
    return fn;
}

AvRevertMmThreadCharacteristicsFn av_revert_mmcss_fn() {
    static const auto fn = resolve_system32<AvRevertMmThreadCharacteristicsFn>(
        L"avrt.dll", "AvRevertMmThreadCharacteristics");
    return fn;
}

CoInitializeExFn ole_co_initialize_ex_fn() {
    static const auto fn = resolve_system32<CoInitializeExFn>(L"ole32.dll", "CoInitializeEx");
    return fn;
}

CoUninitializeFn ole_co_uninitialize_fn() {
    static const auto fn = resolve_system32<CoUninitializeFn>(L"ole32.dll", "CoUninitialize");
    return fn;
}

CoCreateInstanceFn ole_co_create_instance_fn() {
    static const auto fn = resolve_system32<CoCreateInstanceFn>(L"ole32.dll", "CoCreateInstance");
    return fn;
}

CoTaskMemFreeFn ole_co_task_mem_free_fn() {
    static const auto fn = resolve_system32<CoTaskMemFreeFn>(L"ole32.dll", "CoTaskMemFree");
    return fn;
}

PropVariantClearFn ole_prop_variant_clear_fn() {
    static const auto fn = resolve_system32<PropVariantClearFn>(L"ole32.dll", "PropVariantClear");
    return fn;
}

// `PKEY_Device_FriendlyName` ({a45c254e-df1c-4efd-8020-67d146a850e0}, 14).
constexpr PROPERTYKEY kPkeyDeviceFriendlyName = {
    {0xa45c254e, 0xdf1c, 0x4efd, {0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0}},
    14,
};

// Undocumented Windows Core Audio `IPolicyConfig` coclass & interface IID.
// `SetDefaultEndpoint` is vtable slot 13 (after IUnknown slots 0..2 and 10 config methods 3..12).
constexpr CLSID kClsidPolicyConfigClient = {
    0x870af99c, 0x171d, 0x4f9e, {0xaf, 0x0d, 0xe6, 0x3d, 0xf4, 0x0c, 0x2b, 0xc9}};
constexpr IID kIidPolicyConfig = {
    0xf8679f50, 0x850a, 0x41cf, {0x9c, 0x72, 0x43, 0x0f, 0x29, 0x02, 0x90, 0xc8}};

struct IRdxPolicyConfig : public IUnknown {
    virtual HRESULT STDMETHODCALLTYPE GetMixFormat(PCWSTR, void **) = 0;                // slot 3
    virtual HRESULT STDMETHODCALLTYPE GetDeviceFormat(PCWSTR, INT, void **) = 0;        // slot 4
    virtual HRESULT STDMETHODCALLTYPE ResetDeviceFormat(PCWSTR) = 0;                    // slot 5
    virtual HRESULT STDMETHODCALLTYPE SetDeviceFormat(PCWSTR, void *, void *) = 0;      // slot 6
    virtual HRESULT STDMETHODCALLTYPE GetProcessingPeriod(PCWSTR, INT, void *, void *) = 0; // slot 7
    virtual HRESULT STDMETHODCALLTYPE SetProcessingPeriod(PCWSTR, void *) = 0;          // slot 8
    virtual HRESULT STDMETHODCALLTYPE GetShareMode(PCWSTR, void *) = 0;                 // slot 9
    virtual HRESULT STDMETHODCALLTYPE SetShareMode(PCWSTR, void *) = 0;                 // slot 10
    virtual HRESULT STDMETHODCALLTYPE GetPropertyValue(PCWSTR, const PROPERTYKEY &, PROPVARIANT *) = 0; // slot 11
    virtual HRESULT STDMETHODCALLTYPE SetPropertyValue(PCWSTR, const PROPERTYKEY &, PROPVARIANT *) = 0; // slot 12
    virtual HRESULT STDMETHODCALLTYPE SetDefaultEndpoint(PCWSTR wszDeviceId, ERole eRole) = 0; // slot 13
    virtual HRESULT STDMETHODCALLTYPE SetEndpointVisibility(PCWSTR, INT) = 0;           // slot 14
};

class ComGuard {
  public:
    HRESULT init() {
        const auto fn = ole_co_initialize_ex_fn();
        if (!fn) {
            return HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND);
        }
        HRESULT hr = fn(nullptr, COINIT_MULTITHREADED);
        if (SUCCEEDED(hr)) {
            initialized_ = true;
            return S_OK;
        }
        if (hr == RPC_E_CHANGED_MODE) {
            return S_OK;
        }
        return hr;
    }

    ~ComGuard() {
        if (initialized_) {
            if (const auto fn = ole_co_uninitialize_fn()) {
                fn();
            }
        }
    }

  private:
    bool initialized_ = false;
};

std::string wide_to_utf8(const wchar_t *wide) {
    if (!wide || *wide == L'\0') {
        return {};
    }
    const int needed = WideCharToMultiByte(CP_UTF8, 0, wide, -1, nullptr, 0, nullptr, nullptr);
    if (needed <= 1) {
        return {};
    }
    std::string out(static_cast<size_t>(needed), '\0');
    const int written =
        WideCharToMultiByte(CP_UTF8, 0, wide, -1, out.data(), needed, nullptr, nullptr);
    if (written <= 1) {
        return {};
    }
    out.resize(static_cast<size_t>(written - 1));
    return out;
}

std::wstring utf8_to_wide(const char *utf8) {
    if (!utf8 || *utf8 == '\0') {
        return {};
    }
    const int needed = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8, -1, nullptr, 0);
    if (needed <= 1) {
        return {};
    }
    std::wstring out(static_cast<size_t>(needed), L'\0');
    const int written =
        MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8, -1, out.data(), needed);
    if (written <= 1) {
        return {};
    }
    out.resize(static_cast<size_t>(written - 1));
    return out;
}

// Queries the first present `GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL` symbolic link path via
// `cfgmgr32.dll` (strictly read-only; never opens the exclusive control handle).
int32_t find_acx_control_interface_path(std::wstring &out_path, DWORD *out_err = nullptr) {
    out_path.clear();
    if (out_err) {
        *out_err = ERROR_SUCCESS;
    }
    const auto get_size = cm_get_list_size_fn();
    const auto get_list = cm_get_list_fn();
    if (!get_size || !get_list) {
        if (out_err) {
            *out_err = ERROR_MOD_NOT_FOUND;
        }
        return -1;
    }
    GUID guid = GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL;
    for (int attempt = 0; attempt < 3; ++attempt) {
        ULONG len = 0;
        ConfigRet cr = get_size(&len, &guid, nullptr, kCmGetDeviceInterfaceListPresent);
        if (cr != kCrSuccess) {
            if (out_err) {
                *out_err = (cr == kCrBufferSmall) ? ERROR_INSUFFICIENT_BUFFER : ERROR_GEN_FAILURE;
            }
            return -2;
        }
        if (len <= 1) {
            return 0; // Absent
        }
        // Extra trailing NUL guarantees termination even if a driver fills all `len` wchars.
        std::vector<wchar_t> multi_sz(static_cast<size_t>(len) + 1, L'\0');
        cr = get_list(&guid, nullptr, multi_sz.data(), len, kCmGetDeviceInterfaceListPresent);
        if (cr == kCrSuccess) {
            if (multi_sz[0] == L'\0') {
                return 0;
            }
            out_path.assign(multi_sz.data());
            return 1;
        }
        if (cr != kCrBufferSmall) {
            if (out_err) {
                *out_err = ERROR_GEN_FAILURE;
            }
            return -2;
        }
    }
    if (out_err) {
        *out_err = ERROR_INSUFFICIENT_BUFFER;
    }
    return -3;
}

bool query_process_creation_time(HANDLE proc, uint64_t *out_creation_time) {
    FILETIME creation{};
    FILETIME exit_time{};
    FILETIME kernel_time{};
    FILETIME user_time{};
    if (!GetProcessTimes(proc, &creation, &exit_time, &kernel_time, &user_time)) {
        return false;
    }
    const uint64_t ticks =
        (static_cast<uint64_t>(creation.dwHighDateTime) << 32) |
        static_cast<uint64_t>(creation.dwLowDateTime);
    if (ticks == 0) {
        return false;
    }
    *out_creation_time = ticks;
    return true;
}

bool is_rdx_process_image(HANDLE proc) {
    std::vector<wchar_t> buf(MAX_PATH * 4, L'\0');
    DWORD len = static_cast<DWORD>(buf.size());
    if (!QueryFullProcessImageNameW(proc, 0, buf.data(), &len) || len == 0) {
        return false;
    }
    const std::wstring path(buf.data(), len);
    const size_t sep = path.find_last_of(L"\\/");
    std::wstring base = (sep == std::wstring::npos) ? path : path.substr(sep + 1);
    for (wchar_t &ch : base) {
        if (ch >= L'A' && ch <= L'Z') {
            ch = static_cast<wchar_t>(ch + (L'a' - L'A'));
        }
    }
    return base == L"rdx-host.exe" || base == L"rdx.exe" || base == L"rdx-startup.exe";
}

HRESULT create_device_enumerator(ComPtr<IMMDeviceEnumerator> &enumerator) {
    if (!ensure_mmdevapi_loaded()) {
        return HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND);
    }
    const auto create = ole_co_create_instance_fn();
    if (!create) {
        return HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND);
    }
    return create(
        __uuidof(MMDeviceEnumerator),
        nullptr,
        CLSCTX_ALL,
        __uuidof(IMMDeviceEnumerator),
        reinterpret_cast<void **>(enumerator.ReleaseAndGetAddressOf())
    );
}

constexpr REFERENCE_TIME kWasapiBufferDuration = 200000; // 20 ms shared render buffer

// Scoped COM activation helper so `enumerator` and `device` are ALWAYS released before
// `rdx_virtmic_wasapi_open` can delete `stream` (`~ComGuard` -> `CoUninitialize`).
// Also re-activates a fresh `IAudioClient` before retrying S16 PCM if F32 `Initialize` fails.
HRESULT activate_and_initialize_wasapi(
    const wchar_t *wide_id,
    ComPtr<IAudioClient> &out_client,
    bool &out_use_f32
) {
    ComPtr<IMMDeviceEnumerator> enumerator;
    HRESULT hr = create_device_enumerator(enumerator);
    if (FAILED(hr)) {
        return hr;
    }
    ComPtr<IMMDevice> device;
    hr = enumerator->GetDevice(wide_id, &device);
    if (FAILED(hr) || !device) {
        return FAILED(hr) ? hr : E_FAIL;
    }

    const DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM |
                        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    auto make_format = [](WORD tag, WORD bits) -> WAVEFORMATEX {
        WAVEFORMATEX fmt{};
        fmt.wFormatTag = tag;
        fmt.nChannels = RDX_VIRTMIC_CHANNELS;
        fmt.nSamplesPerSec = RDX_VIRTMIC_SAMPLE_RATE;
        fmt.wBitsPerSample = bits;
        fmt.nBlockAlign = fmt.nChannels * (fmt.wBitsPerSample / 8);
        fmt.nAvgBytesPerSec = fmt.nSamplesPerSec * fmt.nBlockAlign;
        return fmt;
    };

    // Per WASAPI contract, each `Initialize` attempt uses a freshly activated `IAudioClient`
    // because a failed `Initialize` leaves the prior client instance unusable.
    auto try_activate_and_init = [&](const WAVEFORMATEX &fmt, ComPtr<IAudioClient> &dst) -> HRESULT {
        ComPtr<IAudioClient> client;
        HRESULT act_hr = device->Activate(
            __uuidof(IAudioClient),
            CLSCTX_ALL,
            nullptr,
            reinterpret_cast<void **>(client.ReleaseAndGetAddressOf())
        );
        if (FAILED(act_hr) || !client) {
            return FAILED(act_hr) ? act_hr : E_FAIL;
        }
        act_hr = client->Initialize(
            AUDCLNT_SHAREMODE_SHARED, flags, kWasapiBufferDuration, 0, &fmt, nullptr);
        if (SUCCEEDED(act_hr)) {
            dst = std::move(client);
        }
        return act_hr;
    };

    const WAVEFORMATEX fmt_f32 = make_format(WAVE_FORMAT_IEEE_FLOAT, 32);
    if (SUCCEEDED(try_activate_and_init(fmt_f32, out_client))) {
        out_use_f32 = true;
        return S_OK;
    }

    const WAVEFORMATEX fmt_s16 = make_format(WAVE_FORMAT_PCM, 16);
    hr = try_activate_and_init(fmt_s16, out_client);
    if (FAILED(hr)) {
        return hr;
    }
    out_use_f32 = false;
    return S_OK;
}

constexpr int32_t kAcxOpenOk = 0;
constexpr int32_t kAcxOpenNotFound = 1;
constexpr int32_t kAcxOpenAccessDenied = 2;
constexpr int32_t kAcxOpenAbiMismatch = 3;
constexpr int32_t kAcxOpenFailed = 4;

struct rdx_wasapi_render {
    ComGuard com;
    ComPtr<IAudioClient> client;
    ComPtr<IAudioRenderClient> render;
    HANDLE ready = nullptr;
    HANDLE stop = nullptr;
    UINT32 buffer_frames = 0;
    bool use_f32 = true;
    bool started = false;

    ~rdx_wasapi_render() {
        if (started && client) {
            client->Stop();
        }
        render.Reset();
        client.Reset();
        if (ready) {
            CloseHandle(ready);
        }
    }
};

} // namespace

// ---- Read-only ACX probe (NEVER opens exclusive handle) ----

extern "C" int32_t rdx_virtmic_acx_probe() {
    std::wstring path;
    return find_acx_control_interface_path(path);
}

// ---- Primary ACX control handle & METHOD_BUFFERED IOCTLs ----

extern "C" int32_t rdx_virtmic_acx_open(
    HANDLE *out_handle,
    RDX_VIRTMIC_INFO *out_info,
    uint32_t *out_win32_error
) {
    if (!out_handle || !out_info || !out_win32_error) {
        return kAcxOpenFailed;
    }
    *out_handle = INVALID_HANDLE_VALUE;
    std::memset(out_info, 0, sizeof(*out_info));
    *out_win32_error = 0;

    std::wstring path;
    DWORD find_err = ERROR_SUCCESS;
    const int32_t found = find_acx_control_interface_path(path, &find_err);
    if (found == 0) {
        return kAcxOpenNotFound;
    }
    if (found < 0 || path.empty()) {
        *out_win32_error = find_err != ERROR_SUCCESS ? find_err : ERROR_GEN_FAILURE;
        return kAcxOpenFailed;
    }

    HANDLE h = CreateFileW(
        path.c_str(),
        GENERIC_READ | GENERIC_WRITE,
        0, // Exclusive control PDO (`WdfDeviceInitSetExclusive(TRUE)`)
        nullptr,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        nullptr
    );
    if (h == INVALID_HANDLE_VALUE) {
        const DWORD err = GetLastError();
        *out_win32_error = err;
        if (err == ERROR_ACCESS_DENIED || err == ERROR_SHARING_VIOLATION) {
            return kAcxOpenAccessDenied;
        }
        if (err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND) {
            return kAcxOpenNotFound;
        }
        return kAcxOpenFailed;
    }

    DWORD returned = 0;
    const BOOL ok = DeviceIoControl(
        h,
        IOCTL_RDX_VIRTMIC_GET_INFO,
        nullptr,
        0,
        out_info,
        static_cast<DWORD>(sizeof(RDX_VIRTMIC_INFO)),
        &returned,
        nullptr
    );
    if (!ok || returned < sizeof(RDX_VIRTMIC_INFO)) {
        *out_win32_error = GetLastError();
        CloseHandle(h);
        return kAcxOpenFailed;
    }
    if (out_info->abi_version != RDX_VIRTMIC_ABI_VERSION ||
        out_info->sample_rate != RDX_VIRTMIC_SAMPLE_RATE ||
        out_info->channels != RDX_VIRTMIC_CHANNELS) {
        CloseHandle(h);
        return kAcxOpenAbiMismatch;
    }

    *out_handle = h;
    return kAcxOpenOk;
}

extern "C" int32_t rdx_virtmic_acx_get_info(
    HANDLE handle,
    RDX_VIRTMIC_INFO *out_info,
    uint32_t *out_win32_error
) {
    if (!handle || handle == INVALID_HANDLE_VALUE || !out_info || !out_win32_error) {
        return 0;
    }
    *out_win32_error = 0;
    DWORD returned = 0;
    const BOOL ok = DeviceIoControl(
        handle,
        IOCTL_RDX_VIRTMIC_GET_INFO,
        nullptr,
        0,
        out_info,
        static_cast<DWORD>(sizeof(RDX_VIRTMIC_INFO)),
        &returned,
        nullptr
    );
    if (!ok || returned < sizeof(RDX_VIRTMIC_INFO)) {
        *out_win32_error = GetLastError();
        return 0;
    }
    return 1;
}

extern "C" int32_t rdx_virtmic_acx_set_state(
    HANDLE handle,
    const RDX_VIRTMIC_STATE *state,
    uint32_t *out_win32_error
) {
    if (!handle || handle == INVALID_HANDLE_VALUE || !state || !out_win32_error) {
        return 0;
    }
    *out_win32_error = 0;
    DWORD returned = 0;
    const BOOL ok = DeviceIoControl(
        handle,
        IOCTL_RDX_VIRTMIC_SET_STATE,
        const_cast<RDX_VIRTMIC_STATE *>(state),
        static_cast<DWORD>(sizeof(RDX_VIRTMIC_STATE)),
        nullptr,
        0,
        &returned,
        nullptr
    );
    if (!ok) {
        *out_win32_error = GetLastError();
        return 0;
    }
    return 1;
}

extern "C" int32_t rdx_virtmic_acx_write_pcm_f32(
    HANDLE handle,
    const float *samples,
    uint32_t frame_count,
    uint32_t sequence,
    RDX_VIRTMIC_WRITE_PCM_RESULT *out_result,
    uint32_t *out_win32_error
) {
    if (!handle || handle == INVALID_HANDLE_VALUE || !samples || !out_result || !out_win32_error) {
        return 0;
    }
    if (frame_count == 0 || frame_count > RDX_VIRTMIC_MAX_WRITE_FRAMES) {
        *out_win32_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    *out_win32_error = 0;

    // Stack buffer avoids heap allocation on the MMCSS Pro Audio feeder thread.
    struct WritePcmF32Packet {
        RDX_VIRTMIC_WRITE_PCM_HEADER header;
        float pcm[RDX_VIRTMIC_MAX_WRITE_FRAMES];
    };
    static_assert(
        offsetof(WritePcmF32Packet, pcm) == sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER),
        "WritePcmF32Packet must have zero padding between header and PCM payload"
    );
    WritePcmF32Packet packet{};
    packet.header.format = RDX_VIRTMIC_FORMAT_PCM_F32;
    packet.header.frame_count = frame_count;
    packet.header.flags = 0;
    packet.header.sequence = sequence;
    std::memcpy(packet.pcm, samples, static_cast<size_t>(frame_count) * sizeof(float));

    const DWORD in_bytes = static_cast<DWORD>(
        sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER) + static_cast<size_t>(frame_count) * sizeof(float)
    );
    DWORD returned = 0;
    const BOOL ok = DeviceIoControl(
        handle,
        IOCTL_RDX_VIRTMIC_WRITE_PCM,
        &packet,
        in_bytes,
        out_result,
        static_cast<DWORD>(sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT)),
        &returned,
        nullptr
    );
    if (!ok || returned < sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT)) {
        *out_win32_error = GetLastError();
        return 0;
    }
    return 1;
}

extern "C" void rdx_virtmic_acx_close(HANDLE handle) {
    if (handle && handle != INVALID_HANDLE_VALUE) {
        CloseHandle(handle);
    }
}

// ---- MMCSS ("Pro Audio") thread boost ----

extern "C" HANDLE rdx_virtmic_mmcss_enter_pro_audio() {
    const auto set_fn = av_set_mmcss_fn();
    if (!set_fn) {
        return nullptr;
    }
    DWORD task_index = 0;
    return set_fn(L"Pro Audio", &task_index);
}

extern "C" void rdx_virtmic_mmcss_leave(HANDLE mmcss_handle) {
    if (!mmcss_handle) {
        return;
    }
    if (const auto revert_fn = av_revert_mmcss_fn()) {
        revert_fn(mmcss_handle);
    }
}

// ---- Read-only WASAPI endpoint enumeration & default-endpoint queries ----

extern "C" {
typedef void (*EndpointVisitor)(const char *id_utf8, const char *name_utf8, void *user_data);
}

// `data_flow`: 0 = eRender, 1 = eCapture.
extern "C" int32_t rdx_virtmic_enum_endpoints(
    uint32_t data_flow,
    EndpointVisitor visitor,
    void *user_data
) {
    if (!visitor || (data_flow != 0 && data_flow != 1)) {
        return E_INVALIDARG;
    }
    ComGuard com;
    HRESULT hr = com.init();
    if (FAILED(hr)) {
        return hr;
    }
    ComPtr<IMMDeviceEnumerator> enumerator;
    hr = create_device_enumerator(enumerator);
    if (FAILED(hr)) {
        return hr;
    }
    ComPtr<IMMDeviceCollection> collection;
    hr = enumerator->EnumAudioEndpoints(
        data_flow == 0 ? eRender : eCapture,
        DEVICE_STATE_ACTIVE,
        &collection
    );
    if (FAILED(hr)) {
        return hr;
    }

    UINT count = 0;
    hr = collection->GetCount(&count);
    if (FAILED(hr)) {
        return hr;
    }

    const auto free_mem = ole_co_task_mem_free_fn();
    const auto clear_pv = ole_prop_variant_clear_fn();
    for (UINT i = 0; i < count; ++i) {
        ComPtr<IMMDevice> device;
        if (FAILED(collection->Item(i, &device)) || !device) {
            continue;
        }
        LPWSTR raw_id = nullptr;
        if (FAILED(device->GetId(&raw_id)) || !raw_id) {
            continue;
        }
        std::string id_utf8 = wide_to_utf8(raw_id);
        if (free_mem) {
            free_mem(raw_id);
        }

        std::string name_utf8;
        ComPtr<IPropertyStore> props;
        if (SUCCEEDED(device->OpenPropertyStore(STGM_READ, &props)) && props) {
            PROPVARIANT pv{};
            if (SUCCEEDED(props->GetValue(kPkeyDeviceFriendlyName, &pv))) {
                if (pv.vt == VT_LPWSTR && pv.pwszVal) {
                    name_utf8 = wide_to_utf8(pv.pwszVal);
                }
                if (clear_pv) {
                    clear_pv(&pv);
                }
            }
        }
        visitor(id_utf8.c_str(), name_utf8.c_str(), user_data);
    }
    return S_OK;
}

// Queries default endpoint IDs for all 3 roles (eConsole, eMultimedia, eCommunications) in one
// `IMMDeviceEnumerator` instance so the 500 ms VB-Cable guard avoids 3x COM init/teardown churn.
// `data_flow`: 0 = eRender, 1 = eCapture.
extern "C" int32_t rdx_virtmic_get_default_endpoint_ids(
    uint32_t data_flow,
    char *out_console,
    char *out_multimedia,
    char *out_comms,
    uint32_t capacity
) {
    if (!out_console || !out_multimedia || !out_comms || capacity == 0 ||
        (data_flow != 0 && data_flow != 1)) {
        return E_INVALIDARG;
    }
    out_console[0] = '\0';
    out_multimedia[0] = '\0';
    out_comms[0] = '\0';

    ComGuard com;
    HRESULT hr = com.init();
    if (FAILED(hr)) {
        return hr;
    }
    ComPtr<IMMDeviceEnumerator> enumerator;
    hr = create_device_enumerator(enumerator);
    if (FAILED(hr)) {
        return hr;
    }
    const EDataFlow flow = data_flow == 0 ? eRender : eCapture;
    char *outputs[3] = {out_console, out_multimedia, out_comms};
    const auto free_mem = ole_co_task_mem_free_fn();
    for (uint32_t role = 0; role < 3; ++role) {
        ComPtr<IMMDevice> device;
        if (FAILED(enumerator->GetDefaultAudioEndpoint(
                flow, static_cast<ERole>(role), &device)) ||
            !device) {
            continue;
        }
        LPWSTR raw_id = nullptr;
        if (FAILED(device->GetId(&raw_id)) || !raw_id) {
            continue;
        }
        const std::string id_utf8 = wide_to_utf8(raw_id);
        if (free_mem) {
            free_mem(raw_id);
        }
        if (!id_utf8.empty() && id_utf8.size() + 1 <= capacity) {
            std::memcpy(outputs[role], id_utf8.c_str(), id_utf8.size() + 1);
        }
    }
    return S_OK;
}

// ---- Best-effort COM IPolicyConfig::SetDefaultEndpoint (vtable slot 13) ----

extern "C" int32_t rdx_virtmic_set_default_endpoint(const char *endpoint_id_utf8, uint32_t role) {
    if (!endpoint_id_utf8 || *endpoint_id_utf8 == '\0' || role > 2) {
        return E_INVALIDARG;
    }
    ComGuard com;
    HRESULT hr = com.init();
    if (FAILED(hr)) {
        return hr;
    }
    const auto create = ole_co_create_instance_fn();
    if (!create) {
        return HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND);
    }
    ComPtr<IRdxPolicyConfig> policy;
    hr = create(
        kClsidPolicyConfigClient,
        nullptr,
        CLSCTX_ALL,
        kIidPolicyConfig,
        reinterpret_cast<void **>(policy.ReleaseAndGetAddressOf())
    );
    if (FAILED(hr) || !policy) {
        return hr;
    }
    const std::wstring wide_id = utf8_to_wide(endpoint_id_utf8);
    if (wide_id.empty()) {
        return E_INVALIDARG;
    }
    return policy->SetDefaultEndpoint(wide_id.c_str(), static_cast<ERole>(role));
}

// ---- Process liveness & creation-time check (for safe crash-recovery journal reconciliation) ----

extern "C" uint64_t rdx_virtmic_current_process_creation_time() {
    uint64_t creation_time = 0;
    return query_process_creation_time(GetCurrentProcess(), &creation_time) ? creation_time : 0;
}

extern "C" int32_t rdx_virtmic_is_pid_alive(uint32_t pid, uint64_t expected_creation_time) {
    if (pid == 0) {
        return 0;
    }
    // Require SYNCHRONIZE (WaitForSingleObject) + PROCESS_QUERY_LIMITED_INFORMATION
    // (GetProcessTimes / QueryFullProcessImageNameW). Never treat ERROR_ACCESS_DENIED as alive:
    // a SYSTEM/PPL process reusing a crashed host's PID must not permanently block restoration.
    HANDLE proc = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!proc) {
        return 0;
    }
    const bool still_running = WaitForSingleObject(proc, 0) == WAIT_TIMEOUT;
    bool matches_owner = false;
    if (still_running) {
        if (expected_creation_time != 0) {
            uint64_t actual_creation_time = 0;
            matches_owner = query_process_creation_time(proc, &actual_creation_time) &&
                            actual_creation_time == expected_creation_time;
        } else {
            matches_owner = is_rdx_process_image(proc);
        }
    }
    CloseHandle(proc);
    return matches_owner ? 1 : 0;
}

// ---- Interim BYO VB-Cable WASAPI shared render client ----

extern "C" int32_t rdx_virtmic_wasapi_open(
    const char *render_endpoint_id_utf8,
    HANDLE stop_event,
    rdx_wasapi_render **out_stream,
    int32_t *out_hresult
) {
    if (!render_endpoint_id_utf8 || !stop_event || !out_stream || !out_hresult) {
        return 0;
    }
    *out_stream = nullptr;
    *out_hresult = S_OK;

    const std::wstring wide_id = utf8_to_wide(render_endpoint_id_utf8);
    if (wide_id.empty()) {
        *out_hresult = E_INVALIDARG;
        return 0;
    }

    rdx_wasapi_render *stream = new (std::nothrow) rdx_wasapi_render();
    if (!stream) {
        *out_hresult = E_OUTOFMEMORY;
        return 0;
    }
    stream->stop = stop_event;
    auto fail = [&](HRESULT hr) -> int32_t {
        *out_hresult = hr;
        delete stream;
        return 0;
    };

    HRESULT hr = stream->com.init();
    if (FAILED(hr)) {
        return fail(hr);
    }
    // Temporary COM objects (`IMMDeviceEnumerator`, `IMMDevice`) live strictly inside
    // `activate_and_initialize_wasapi` so they are always released BEFORE `fail` can delete
    // `stream` (`~ComGuard` -> `CoUninitialize`).
    hr = activate_and_initialize_wasapi(wide_id.c_str(), stream->client, stream->use_f32);
    if (FAILED(hr)) {
        return fail(hr);
    }

    hr = stream->client->GetBufferSize(&stream->buffer_frames);
    if (FAILED(hr) || stream->buffer_frames == 0) {
        return fail(FAILED(hr) ? hr : E_FAIL);
    }
    stream->ready = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!stream->ready) {
        return fail(HRESULT_FROM_WIN32(GetLastError()));
    }
    hr = stream->client->SetEventHandle(stream->ready);
    if (SUCCEEDED(hr)) {
        hr = stream->client->GetService(IID_PPV_ARGS(&stream->render));
    }
    if (FAILED(hr)) {
        return fail(hr);
    }
    hr = stream->client->Start();
    if (FAILED(hr)) {
        return fail(hr);
    }
    stream->started = true;
    *out_stream = stream;
    return 1;
}

// Writes `frame_count` mono 48 kHz f32 samples to the WASAPI render stream.
// Returns: 1 = written, 0 = timeout, 2 = stopped, -1 = failed.
extern "C" int32_t rdx_virtmic_wasapi_write_f32(
    rdx_wasapi_render *stream,
    const float *samples,
    uint32_t frame_count,
    uint32_t timeout_ms,
    int32_t *out_hresult
) {
    if (!stream || !samples || frame_count == 0 || !out_hresult) {
        return -1;
    }
    *out_hresult = S_OK;
    uint32_t written = 0;

    while (written < frame_count) {
        if (WaitForSingleObject(stream->stop, 0) == WAIT_OBJECT_0) {
            return 2;
        }
        UINT32 padding = 0;
        HRESULT hr = stream->client->GetCurrentPadding(&padding);
        if (FAILED(hr)) {
            *out_hresult = hr;
            return -1;
        }
        const UINT32 avail =
            stream->buffer_frames > padding ? (stream->buffer_frames - padding) : 0;
        if (avail == 0) {
            const HANDLE waits[2] = {stream->stop, stream->ready};
            const DWORD woke = WaitForMultipleObjects(2, waits, FALSE, timeout_ms);
            if (woke == WAIT_OBJECT_0) {
                return 2;
            }
            if (woke == WAIT_TIMEOUT) {
                return 0;
            }
            if (woke != WAIT_OBJECT_0 + 1) {
                *out_hresult = HRESULT_FROM_WIN32(GetLastError());
                return -1;
            }
            continue;
        }

        const UINT32 chunk = (frame_count - written) < avail ? (frame_count - written) : avail;
        BYTE *dst = nullptr;
        hr = stream->render->GetBuffer(chunk, &dst);
        if (FAILED(hr) || !dst) {
            *out_hresult = FAILED(hr) ? hr : E_POINTER;
            return -1;
        }
        if (stream->use_f32) {
            std::memcpy(dst, samples + written, static_cast<size_t>(chunk) * sizeof(float));
        } else {
            auto *pcm16 = reinterpret_cast<int16_t *>(dst);
            for (UINT32 i = 0; i < chunk; ++i) {
                float v = samples[written + i];
                if (!std::isfinite(v) || v == 0.0f) {
                    pcm16[i] = 0;
                } else if (v >= 1.0f) {
                    pcm16[i] = INT16_MAX;
                } else if (v <= -1.0f) {
                    pcm16[i] = INT16_MIN;
                } else {
                    pcm16[i] = static_cast<int16_t>(std::lround(v * 32767.0f));
                }
            }
        }
        hr = stream->render->ReleaseBuffer(chunk, 0);
        if (FAILED(hr)) {
            *out_hresult = hr;
            return -1;
        }
        written += chunk;
    }
    return 1;
}

extern "C" void rdx_virtmic_wasapi_close(rdx_wasapi_render *stream) { delete stream; }

extern "C" HANDLE rdx_virtmic_stop_event() { return CreateEventW(nullptr, TRUE, FALSE, nullptr); }
