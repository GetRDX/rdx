// System sound capture of the Windows host (Windows Direct host design §4.10, issue #165).
// WASAPI loopback in shared, event-driven mode, asked for 48 kHz stereo PCM16. The primary
// mode is process loopback excluding a process tree (the host's own), which captures the
// system's sound without the host's and follows a default-device change by itself; the
// fallback is loopback of the default render endpoint. One stream is opened, read and closed
// on one thread, which owns its COM apartment; only the stop event is shared with others.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <audioclient.h>
#include <audioclientactivationparams.h>
#include <mmdeviceapi.h>
#include <wrl/client.h>
#include <atomic>
#include <cstdint>
#include <cstring>
#include <new>

using Microsoft::WRL::ComPtr;

namespace {
enum : int32_t {
    kModeProcessExclude = 1,
    kModeEndpoint = 2,
};
// Open's failure stages; the HRESULT goes beside them.
enum : int32_t {
    kOpenOk = 0,
    kOpenInvalid = 1,
    kOpenCom = 2,
    kOpenActivate = 3,
    kOpenFormat = 4,
    kOpenService = 5,
    kOpenStart = 6,
};
enum : int32_t {
    kReadTimeout = 0,
    kReadPacket = 1,
    kReadStopped = 2,
    kReadFailed = -1,
    kReadTooLarge = -2,
};
constexpr uint32_t kRate = 48000;
constexpr uint16_t kChannels = 2;
constexpr uint16_t kBits = 16;
// The shared buffer: twice the usual 10 ms device period, as Microsoft's loopback sample asks.
constexpr REFERENCE_TIME kBufferDuration = 200000;
constexpr DWORD kActivateWaitMs = 5000;
// Returned by process loopback activation when mmdevapi.dll or its export is missing.
constexpr HRESULT kMissing = HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND);

// avrt.dll and mmdevapi.dll are resolved from System32 at run time instead of imported, so the
// host's import table stays inside the packager's system-library allowlist (as mf_runtime.h does
// for Media Foundation). A missing library or export fails the capture start (activation) or
// skips the scheduler boost (avrt); the host's session is unaffected either way.
using ActivateFunction = decltype(&::ActivateAudioInterfaceAsync);
using SetCharacteristicsFunction = HANDLE(WINAPI *)(LPCWSTR, LPDWORD);
using RevertFunction = BOOL(WINAPI *)(HANDLE);

template <typename Function>
Function resolve(const wchar_t *library, const char *name) {
    HMODULE module = LoadLibraryExW(library, nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!module) return nullptr;
    return reinterpret_cast<Function>(reinterpret_cast<void *>(GetProcAddress(module, name)));
}

ActivateFunction activate_function() {
    static const ActivateFunction function =
        resolve<ActivateFunction>(L"mmdevapi.dll", "ActivateAudioInterfaceAsync");
    return function;
}

SetCharacteristicsFunction set_characteristics_function() {
    static const SetCharacteristicsFunction function =
        resolve<SetCharacteristicsFunction>(L"avrt.dll", "AvSetMmThreadCharacteristicsW");
    return function;
}

RevertFunction revert_function() {
    static const RevertFunction function =
        resolve<RevertFunction>(L"avrt.dll", "AvRevertMmThreadCharacteristics");
    return function;
}

// Completes ActivateAudioInterfaceAsync. Agile, as the call requires, so it may complete on
// any thread; the opener waits on the event.
class Activation final : public IActivateAudioInterfaceCompletionHandler, public IAgileObject {
  public:
    HANDLE done = CreateEventW(nullptr, TRUE, FALSE, nullptr);

    ~Activation() {
        if (done) CloseHandle(done);
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return ++references_; }
    ULONG STDMETHODCALLTYPE Release() override {
        const ULONG left = --references_;
        if (left == 0) delete this;
        return left;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void **object) override {
        if (!object) return E_POINTER;
        if (id == __uuidof(IUnknown) || id == __uuidof(IActivateAudioInterfaceCompletionHandler)) {
            *object = static_cast<IActivateAudioInterfaceCompletionHandler *>(this);
        } else if (id == __uuidof(IAgileObject)) {
            *object = static_cast<IAgileObject *>(this);
        } else {
            *object = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE ActivateCompleted(IActivateAudioInterfaceAsyncOperation *) override {
        SetEvent(done);
        return S_OK;
    }

  private:
    std::atomic<ULONG> references_{1};
};

HRESULT activate_process_loopback(DWORD process_id, ComPtr<IAudioClient> &client) {
    AUDIOCLIENT_ACTIVATION_PARAMS params{};
    params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
    params.ProcessLoopbackParams.TargetProcessId = process_id;
    params.ProcessLoopbackParams.ProcessLoopbackMode = PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE;
    PROPVARIANT activation{};
    activation.vt = VT_BLOB;
    activation.blob.cbSize = sizeof(params);
    activation.blob.pBlobData = reinterpret_cast<BYTE *>(&params);

    const ActivateFunction activate = activate_function();
    if (!activate) return kMissing;
    Activation *handler = new (std::nothrow) Activation();
    if (!handler) return E_OUTOFMEMORY;
    if (!handler->done) {
        handler->Release();
        return HRESULT_FROM_WIN32(GetLastError());
    }
    ComPtr<IActivateAudioInterfaceAsyncOperation> operation;
    HRESULT result = activate(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                                  __uuidof(IAudioClient), &activation, handler, &operation);
    if (SUCCEEDED(result)) {
        result = WaitForSingleObject(handler->done, kActivateWaitMs) == WAIT_OBJECT_0
                     ? S_OK
                     : HRESULT_FROM_WIN32(ERROR_TIMEOUT);
    }
    HRESULT activated = E_FAIL;
    ComPtr<IUnknown> unknown;
    if (SUCCEEDED(result)) result = operation->GetActivateResult(&activated, &unknown);
    if (SUCCEEDED(result)) result = activated;
    if (SUCCEEDED(result)) result = unknown.As(&client);
    handler->Release();
    return result;
}

HRESULT activate_endpoint(ComPtr<IAudioClient> &client) {
    ComPtr<IMMDeviceEnumerator> enumerator;
    HRESULT result = CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL,
                                      IID_PPV_ARGS(&enumerator));
    ComPtr<IMMDevice> device;
    if (SUCCEEDED(result)) result = enumerator->GetDefaultAudioEndpoint(eRender, eConsole, &device);
    if (SUCCEEDED(result)) {
        result = device->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr,
                                  reinterpret_cast<void **>(client.ReleaseAndGetAddressOf()));
    }
    return result;
}
} // namespace

struct rdx_loopback {
    bool com_initialized = false;
    // The reading thread's place in the multimedia scheduler, so it keeps time under load.
    HANDLE mmcss = nullptr;
    ComPtr<IAudioClient> client;
    ComPtr<IAudioCaptureClient> capture;
    HANDLE ready = nullptr;
    HANDLE stop = nullptr;
    bool started = false;

    ~rdx_loopback() {
        if (started) client->Stop();
        capture.Reset();
        client.Reset();
        if (ready) CloseHandle(ready);
        if (mmcss) revert_function()(mmcss);
        if (com_initialized) CoUninitialize();
    }
};

struct rdx_loopback_packet {
    uint32_t frames;
    uint32_t flags;
    uint64_t device_position;
    uint64_t qpc_position;
};

extern "C" int32_t rdx_loopback_open(int32_t mode, uint32_t process_id, void *stop_event,
                                     rdx_loopback **out, int32_t *hresult) {
    if (!out || !hresult || !stop_event) return kOpenInvalid;
    *out = nullptr;
    *hresult = S_OK;
    if (mode != kModeProcessExclude && mode != kModeEndpoint) return kOpenInvalid;
    if (mode == kModeProcessExclude && process_id == 0) return kOpenInvalid;
    rdx_loopback *stream = new (std::nothrow) rdx_loopback();
    if (!stream) {
        *hresult = E_OUTOFMEMORY;
        return kOpenCom;
    }
    stream->stop = stop_event;
    auto fail = [&](int32_t stage, HRESULT result) {
        *hresult = result;
        delete stream;
        return stage;
    };

    HRESULT result = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (FAILED(result) && result != RPC_E_CHANGED_MODE) return fail(kOpenCom, result);
    stream->com_initialized = SUCCEEDED(result);
    // Without it the thread still reads, at its normal priority.
    DWORD task_index = 0;
    if (const SetCharacteristicsFunction set = set_characteristics_function()) {
        stream->mmcss = set(L"Audio", &task_index);
    }

    result = mode == kModeProcessExclude ? activate_process_loopback(process_id, stream->client)
                                         : activate_endpoint(stream->client);
    if (FAILED(result)) return fail(kOpenActivate, result);

    WAVEFORMATEX format{};
    format.wFormatTag = WAVE_FORMAT_PCM;
    format.nChannels = kChannels;
    format.nSamplesPerSec = kRate;
    format.wBitsPerSample = kBits;
    format.nBlockAlign = kChannels * kBits / 8;
    format.nAvgBytesPerSec = kRate * format.nBlockAlign;
    const DWORD flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK |
                        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM |
                        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    result = stream->client->Initialize(AUDCLNT_SHAREMODE_SHARED, flags, kBufferDuration, 0,
                                        &format, nullptr);
    if (FAILED(result)) return fail(kOpenFormat, result);

    stream->ready = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!stream->ready) return fail(kOpenService, HRESULT_FROM_WIN32(GetLastError()));
    result = stream->client->SetEventHandle(stream->ready);
    if (SUCCEEDED(result)) result = stream->client->GetService(IID_PPV_ARGS(&stream->capture));
    if (FAILED(result)) return fail(kOpenService, result);

    result = stream->client->Start();
    if (FAILED(result)) return fail(kOpenStart, result);
    stream->started = true;
    *out = stream;
    return kOpenOk;
}

// Reads the next packet into `samples` (interleaved, left then right), waiting up to
// `timeout_ms` for one. A silent packet copies nothing. The stop event ends the wait.
extern "C" int32_t rdx_loopback_read(rdx_loopback *stream, int16_t *samples,
                                     uint32_t capacity_frames, uint32_t timeout_ms,
                                     rdx_loopback_packet *packet, int32_t *hresult) {
    if (!stream || !samples || !packet || !hresult) return kReadFailed;
    *hresult = S_OK;
    for (;;) {
        if (WaitForSingleObject(stream->stop, 0) == WAIT_OBJECT_0) return kReadStopped;
        UINT32 pending = 0;
        HRESULT result = stream->capture->GetNextPacketSize(&pending);
        if (FAILED(result)) {
            *hresult = result;
            return kReadFailed;
        }
        if (pending == 0) {
            const HANDLE waits[2] = {stream->stop, stream->ready};
            const DWORD woke = WaitForMultipleObjects(2, waits, FALSE, timeout_ms);
            if (woke == WAIT_OBJECT_0) return kReadStopped;
            if (woke == WAIT_TIMEOUT) return kReadTimeout;
            if (woke != WAIT_OBJECT_0 + 1) {
                *hresult = HRESULT_FROM_WIN32(GetLastError());
                return kReadFailed;
            }
            continue;
        }
        BYTE *data = nullptr;
        UINT32 frames = 0;
        DWORD flags = 0;
        UINT64 device_position = 0;
        UINT64 qpc_position = 0;
        result = stream->capture->GetBuffer(&data, &frames, &flags, &device_position, &qpc_position);
        if (FAILED(result)) {
            *hresult = result;
            return kReadFailed;
        }
        if (result == AUDCLNT_S_BUFFER_EMPTY) continue;
        if (frames > capacity_frames) {
            stream->capture->ReleaseBuffer(frames);
            return kReadTooLarge;
        }
        if (!(flags & AUDCLNT_BUFFERFLAGS_SILENT) && frames > 0) {
            if (!data) {
                stream->capture->ReleaseBuffer(frames);
                *hresult = E_POINTER;
                return kReadFailed;
            }
            std::memcpy(samples, data, size_t{frames} * kChannels * sizeof(int16_t));
        }
        result = stream->capture->ReleaseBuffer(frames);
        if (FAILED(result)) {
            *hresult = result;
            return kReadFailed;
        }
        packet->frames = frames;
        packet->flags = flags;
        packet->device_position = device_position;
        packet->qpc_position = qpc_position;
        return kReadPacket;
    }
}

extern "C" void rdx_loopback_close(rdx_loopback *stream) { delete stream; }

// The stop event a caller owns: manual-reset, so every later read sees it.
extern "C" HANDLE rdx_loopback_stop_event() { return CreateEventW(nullptr, TRUE, FALSE, nullptr); }
