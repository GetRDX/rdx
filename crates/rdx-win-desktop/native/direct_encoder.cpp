// Direct media encoder of the Windows host (docs/direct.md §8.6): Desktop Duplication
// textures stay on the GPU, a video processor converts BGRA to NV12, and the hardware H.264,
// HEVC or AV1 Media Foundation transform encodes with at most one frame in flight. Where an encoder is
// made for software (kFlagSoftware), Microsoft's software H.264 transform encodes instead, from
// the NV12 picture read back through a staging texture, synchronously on the encoder thread. The
// admission gate is
// asked before every encode; key frames come only at start, on a size change, on a codec change
// and on request. A
// frame-rate cap (none unless set) spaces encode starts; a capture that comes earlier waits as the
// pending one, and a key frame never waits. A picture too large for H.264 level 6.2 at the rate
// captures come is held to the rate the level allows it (capture_level.h).
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include <codecapi.h>
#include <strmif.h>
#include <wmcodecdsp.h>
#include <wrl/client.h>
#include "direct_encoder.h"
#include "mf_runtime.h"
#include "nvenc_encoder.h"
#include "../../rdx-host/native/capture_level.h"
#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <memory>
#include <mutex>
#include <new>
#include <thread>
#include <utility>
#include <vector>

using Microsoft::WRL::ComPtr;

namespace {
using rdx_win_enc::codec_bit;
using rdx_win_enc::kBusy;
using rdx_win_enc::kCodecAv1;
using rdx_win_enc::kCodecH264;
using rdx_win_enc::kCodecHevc;
using rdx_win_enc::kCodecHevc444;
using rdx_win_enc::kFailed;
using rdx_win_enc::kFlagCbr;
using rdx_win_enc::kFlagForceMft;
using rdx_win_enc::kFlagSoftware;
using rdx_win_enc::kInvalid;
using rdx_win_enc::kNv12Surfaces;
using rdx_win_enc::kOk;
using rdx_win_enc::kUnavailable;
using rdx_win_enc::kVendorNvidia;
using rdx_win_enc::known_codec;
// Failure status of the watchdog (§8.7); Media Foundation failures are negative HRESULTs.
constexpr int32_t kStatusStalled = 1;
constexpr int64_t kStallUs = 500'000;
// MFVideoFormat_AV1 (FCC 'AV01'), spelled out so that the build does not depend on an SDK that names it.
constexpr GUID kSubtypeAv1 = {0x31305641, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};
// Long enough that key frames come only on request (§8.6): about 19 hours at 60 fps.
constexpr uint32_t kGopFrames = 0x3fffffff;
// At most this many outputs are taken from a software transform that refused input (drain_software).
constexpr uint32_t kMaxDrained = 4;
constexpr size_t kTimingSamples = 256;
constexpr auto kStopWait = std::chrono::milliseconds(700);
// Development override (RDX_DIRECT_MEDIA_ENCODER=mft): skip Direct NVENC and use MFT.
std::atomic<bool> g_force_mft{false};
// How long closing a transform session that holds no frame waits for METransformDrainComplete
// (measured under 1 ms) before going on to release it. It bounds only that wait for an event: the
// transform's own calls while closing (ProcessMessage with the drain request and END_STREAMING, and
// Shutdown) have no bound of ours and return when the vendor's code does.
constexpr int64_t kDrainWaitUs = 100'000;
// The wire's highest max_fps (quality controls), and the highest frame-rate hint.
constexpr uint32_t kMaxCapFps = 240;
// The rates a Media Foundation transform (H.264, HEVC, AV1) takes (BITRATE_CEILING_MAX_ENCODER).
constexpr uint32_t kMinBitrate = 100'000;
constexpr uint32_t kMaxBitrate = 200'000'000;
constexpr uint32_t kMaxTransformBitrate = 200'000'000;
// A held capture is started a little after the cap's interval ends, so one arriving on its edge is
// encoded itself rather than the older one held before it.
constexpr int64_t kCapLateUs = 2'000;
// Ping-pong shared DXGI handoff texture ring size (producer writes one slot while encoder reads the other).
constexpr uint32_t kSharedRingSlots = 2;
constexpr size_t kMaxDirtyRects = 256;
// Windows MFT LTR/RPI configuration.
// CODECAPI_AVEncVideoLTRBufferControl: high 16 bits = trust mode (1 = "Trust Until"; 0 is
// reserved/invalid on H.264), low 16 bits = max LTR frames.
// CODECAPI_AVEncVideoUseLTRFrame: high 16 bits = constraint flag (1 is the only valid value on
// H.264), low 16 bits = LTR reference bitmap.
constexpr uint32_t kMftLtrSlots = 2;
constexpr uint32_t kMftLtrTrustMode = 1u << 16;
constexpr uint32_t kMftUseLtrConstraint = 1u << 16;
constexpr uint32_t kMftLtrRefreshInterval = 30;
constexpr size_t kMftRefRingSize = 64;

int64_t host_time_us() {
    static const int64_t frequency = [] {
        LARGE_INTEGER value{};
        QueryPerformanceFrequency(&value);
        return value.QuadPart;
    }();
    LARGE_INTEGER now{};
    QueryPerformanceCounter(&now);
    const int64_t ticks = now.QuadPart;
    return ticks / frequency * 1'000'000 + ticks % frequency * 1'000'000 / frequency;
}

struct MfScope {
    HRESULT result = rdx_mf::Startup();
    ~MfScope() {
        if (SUCCEEDED(result)) rdx_mf::Shutdown();
    }
};

struct ComScope {
    HRESULT result = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    ~ComScope() {
        if (SUCCEEDED(result)) CoUninitialize();
    }
};

struct Event {
    // The transform session that raised it; events of a closed session are ignored.
    uint64_t generation;
    MediaEventType type;
    HRESULT status;
};

// Events from the transform, filled by its callback and drained by the encoder thread. It
// outlives the encoder while a callback is still pending at teardown, so it owns the handle.
struct Mailbox {
    std::mutex lock;
    std::deque<Event> events;
    HANDLE wake = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    bool closed = false;
    // Sessions up to this generation are closed: their callbacks neither queue events nor ask
    // the transform for more.
    uint64_t retired = 0;
    ~Mailbox() {
        if (wake) CloseHandle(wake);
    }
};

class EventCallback final : public IMFAsyncCallback {
public:
    EventCallback(std::shared_ptr<Mailbox> box, ComPtr<IMFMediaEventGenerator> generator, uint64_t generation)
        : box_(std::move(box)), generator_(std::move(generator)), generation_(generation) {}

    STDMETHODIMP QueryInterface(REFIID id, void** out) override {
        if (!out) return E_POINTER;
        if (id == __uuidof(IUnknown) || id == __uuidof(IMFAsyncCallback)) {
            *out = static_cast<IMFAsyncCallback*>(this);
            AddRef();
            return S_OK;
        }
        *out = nullptr;
        return E_NOINTERFACE;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return ++references_; }
    STDMETHODIMP_(ULONG) Release() override {
        const ULONG left = --references_;
        if (!left) delete this;
        return left;
    }
    STDMETHODIMP GetParameters(DWORD*, DWORD*) override { return E_NOTIMPL; }
    STDMETHODIMP Invoke(IMFAsyncResult* result) override {
        ComPtr<IMFMediaEvent> event;
        HRESULT status = generator_->EndGetEvent(result, &event);
        MediaEventType type = MEError;
        if (SUCCEEDED(status)) {
            event->GetType(&type);
            event->GetStatus(&status);
        }
        {
            std::lock_guard<std::mutex> guard(box_->lock);
            if (box_->closed || generation_ <= box_->retired) return S_OK;
            box_->events.push_back({generation_, type, status});
            SetEvent(box_->wake);
        }
        if (type != MEError && SUCCEEDED(status)) arm();
        return S_OK;
    }
    void arm() {
        const HRESULT result = generator_->BeginGetEvent(this, nullptr);
        if (FAILED(result)) {
            std::lock_guard<std::mutex> guard(box_->lock);
            if (box_->closed || generation_ <= box_->retired) return;
            box_->events.push_back({generation_, MEError, result});
            SetEvent(box_->wake);
        }
    }

private:
    std::atomic<ULONG> references_{1};
    std::shared_ptr<Mailbox> box_;
    ComPtr<IMFMediaEventGenerator> generator_;
    uint64_t generation_;
};

uint32_t device_vendor(ID3D11Device* device) {
    ComPtr<IDXGIDevice> dxgi;
    ComPtr<IDXGIAdapter> adapter;
    DXGI_ADAPTER_DESC desc{};
    if (FAILED(device->QueryInterface(IID_PPV_ARGS(&dxgi))) || FAILED(dxgi->GetAdapter(&adapter)) ||
        FAILED(adapter->GetDesc(&desc))) return 0;
    return desc.VendorId;
}

// The adapter that drives the primary display, which Desktop Duplication uses.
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

uint32_t adapter_vendor(IDXGIAdapter1* adapter) {
    DXGI_ADAPTER_DESC1 desc{};
    return adapter && SUCCEEDED(adapter->GetDesc1(&desc)) ? desc.VendorId : 0;
}

const GUID& subtype_of(uint32_t codec) {
    if (codec == kCodecAv1) return kSubtypeAv1;
    return codec == kCodecHevc ? MFVideoFormat_HEVC : MFVideoFormat_H264;
}

// Hardware encoders of `codec` that take NV12, best first, that name `vendor`
// (MFT_ENUM_HARDWARE_VENDOR_ID).
std::vector<ComPtr<IMFActivate>> hardware_encoders(uint32_t vendor, uint32_t codec) {
    std::vector<ComPtr<IMFActivate>> found;
    MFT_REGISTER_TYPE_INFO input{MFMediaType_Video, MFVideoFormat_NV12};
    MFT_REGISTER_TYPE_INFO output{MFMediaType_Video, subtype_of(codec)};
    IMFActivate** activates = nullptr;
    UINT32 count = 0;
    if (FAILED(rdx_mf::TEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                         &input, &output, &activates, &count))) return found;
    wchar_t wanted[16]{};
    swprintf_s(wanted, L"VEN_%04X", vendor);
    for (UINT32 index = 0; index < count; ++index) {
        wchar_t* name = nullptr;
        UINT32 length = 0;
        const bool matches = SUCCEEDED(activates[index]->GetAllocatedString(
                                 MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, &name, &length)) &&
                             _wcsicmp(name, wanted) == 0;
        CoTaskMemFree(name);
        if (matches) found.emplace_back(activates[index]);
        activates[index]->Release();
    }
    CoTaskMemFree(activates);
    return found;
}

HRESULT set_codec(ICodecAPI* codec, const GUID& property, uint32_t value) {
    VARIANT variant;
    VariantInit(&variant);
    variant.vt = VT_UI4;
    variant.ulVal = value;
    return codec->SetValue(&property, &variant);
}

HRESULT set_codec_bool(ICodecAPI* codec, const GUID& property, bool value) {
    VARIANT variant;
    VariantInit(&variant);
    variant.vt = VT_BOOL;
    variant.boolVal = value ? VARIANT_TRUE : VARIANT_FALSE;
    return codec->SetValue(&property, &variant);
}

struct Config {
    uint32_t bitrate_bps;
    uint32_t expected_fps;
    uint32_t max_qp;
    uint32_t flags;
    // The size of the encoded picture; both 0 encodes at the size of the submitted texture. A
    // different size is made by the video processor, in the same blit that converts to NV12.
    uint32_t output_width;
    uint32_t output_height;
    // kCodecH264, kCodecHevc or kCodecAv1: the codec of the sessions opened from now on.
    uint32_t codec;
};

struct Stats {
    uint64_t submitted, encoded, key_frames, replaced_pending, refreshes, failures, sessions, gate_closed, stalls;
    // Sessions that asked for no input within kStallUs while a frame waited for one.
    uint64_t starved;
    uint32_t encode_p50_us, encode_p90_us, encode_max_us;
    // Transform sessions left open because they never gave back a frame they held (close_session).
    uint32_t leaked_sessions;
};

// The last argument is the codec of the session that encoded the access unit.
using OutputFn = void (*)(void*, const uint8_t*, size_t, int32_t, const uint8_t*, size_t, int64_t, int64_t,
                          uint32_t, uint32_t, uint32_t);
using FailureFn = void (*)(void*, int32_t);
using AdmissionFn = int32_t (*)(void*);

// Everything the encoder thread alone touches: the transform or NVENC session and its GPU objects.
struct Session {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11VideoDevice> video_device;
    ComPtr<ID3D11VideoContext> video_context;
    ComPtr<ID3D11VideoProcessorEnumerator> enumerator;
    ComPtr<ID3D11VideoProcessor> processor;
    ComPtr<ID3D11Texture2D> surfaces[kNv12Surfaces];
    ComPtr<ID3D11VideoProcessorOutputView> outputs[kNv12Surfaces];
    // Per-slot cached VP input views for the ping-pong shared ring (invalidated on newest_generation).
    ComPtr<ID3D11VideoProcessorInputView> ring_inputs[kSharedRingSlots];
    uint64_t input_generation = 0;
    uint32_t next_surface = 0;
    // Direct NVENC session (synchronous, zero-copy D3D11); null when using MFT.
    std::unique_ptr<rdx_nvenc::NvencSession> nvenc;
    bool is_nvenc = false;
    // Set when `invalidate_after` succeeded so the next encoded P-frame reports recovery=true.
    bool rpi_recovery_pending = false;
    // Windows MFT LTR/RPI tracking (when CODECAPI_AVEncVideoLTRBufferControl is supported).
    struct MftLtrSlot {
        int64_t capture_us = 0;
        bool valid = false;
        bool aliased = false;
    };
    struct MftRecentRef {
        int64_t capture_us = 0;
        bool valid = false;
        bool invalidated = false;
        bool aliased = false;
    };
    struct MftLtrState {
        bool has_max_capture_us = false;
        int64_t max_capture_us = 0;
        uint32_t next_slot = 0;
        uint32_t frames_since_ltr = 0;
        uint32_t pending_use_ltr_mask = 0;
        MftLtrSlot slots[kMftLtrSlots]{};
        MftRecentRef recent[kMftRefRingSize]{};
        size_t recent_head = 0;
    };
    bool mft_ltr_enabled = false;
    MftLtrState mft_ltr;
    ComPtr<IMFDXGIDeviceManager> manager;
    // The software transform's: where each converted picture is read back to memory.
    ComPtr<ID3D11Texture2D> readback;
    // The activation object the transform came from; it is shut down with the transform.
    ComPtr<IMFActivate> activate;
    ComPtr<IMFTransform> transform;
    ComPtr<ICodecAPI> codec;
    ComPtr<EventCallback> callback;
    DWORD input_stream = 0;
    DWORD output_stream = 0;
    bool provides_samples = false;
    DWORD output_size = 0;
    // Pooled output sample/buffer when !provides_samples (reused synchronously in take_output).
    ComPtr<IMFSample> output_sample;
    ComPtr<IMFMediaBuffer> output_buffer;
    DWORD output_capacity = 0;
    // Streaming began, so closing drains the transform first.
    bool streaming = false;
    // kCodecH264, kCodecHevc, kCodecAv1 or kCodecHevc444; a session codes one codec for its whole life.
    uint32_t codec_id = 0;
    // Microsoft's software transform: synchronous, with no events, and fed from memory.
    bool is_software = false;
    // The encoded picture, even-sized; the texture it is made from is `in_width` by `in_height`.
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t in_width = 0;
    uint32_t in_height = 0;
    uint32_t need_input = 0;
    // Frames given to the transform whose output has not been taken yet.
    uint32_t owed_outputs = 0;
    std::vector<uint8_t> header;
    uint32_t bitrate = 0;
    uint32_t expected_fps = 60;
    // A new mean bit rate waits for the next session: the transform refused it mid-stream, or it is
    // the software transform's, which takes one mid-stream and keeps coding at the one it was
    // created with. `bitrate` is still the one the session codes at.
    bool is_rate_waiting = false;
    uint32_t max_qp = 0;
    uint64_t generation = 0;
    // Since when a frame has waited for the transform to ask for input; 0 while none waits.
    int64_t starved_since_us = 0;

    bool is_open() const { return (nvenc && nvenc->is_open()) || transform != nullptr; }
    bool is_bgra_444() const { return codec_id == kCodecHevc444; }
};

struct Encoder {
    Config config{};
    OutputFn output = nullptr;
    FailureFn failure = nullptr;
    AdmissionFn admission = nullptr;
    void* context = nullptr;
    MfScope mf;
    std::shared_ptr<Mailbox> box = std::make_shared<Mailbox>();
    std::thread worker;

    mutable std::mutex lock;
    std::condition_variable settled;
    // Shared under `lock`.
    // Source capture device (producer) and encode device (consumer): decoupled via a 2-slot
    // ping-pong DXGI shared keyed-mutex texture ring when possible, falling back cleanly to the
    // same device if OpenSharedResource1 fails.
    struct SharedSlot {
        ComPtr<ID3D11Texture2D> src_texture;
        ComPtr<IDXGIKeyedMutex> src_mutex;
        ComPtr<ID3D11Texture2D> enc_texture;
        ComPtr<IDXGIKeyedMutex> enc_mutex;
    };
    ComPtr<ID3D11Device> source_device;
    ComPtr<ID3D11DeviceContext> source_context;
    SharedSlot ring[kSharedRingSlots]{};
    uint32_t newest_slot = 0;
    bool has_newest_frame = false;
    int32_t encode_in_use_slot = -1;
    int32_t write_in_use_slot = -1;
    // Keeps the producer's acquired ring texture and keyed mutex alive across reset_ring() on a
    // concurrent device-removed failure so commit/abort never UAFs or leaks AcquireSync(0).
    ComPtr<ID3D11Texture2D> active_write_texture;
    ComPtr<IDXGIKeyedMutex> active_write_mutex;
    uint64_t active_write_generation = 0;
    std::vector<RECT> newest_dirty_rects;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> device_context;
    ComPtr<ID3D11Texture2D> staging;
    std::atomic<bool> is_decoupled{false};
    uint64_t newest_generation = 0;
    uint32_t newest_width = 0;
    uint32_t newest_height = 0;
    int64_t newest_capture_us = 0;
    bool pending = false;
    // The pending frame is a refresh of the newest texture, which the viewer already has: it waits
    // for the cap like a capture but spends none of its interval (`cap_started`), so a change that
    // arrives right after an idle refresh is encoded at once. A forced key frame spends it anyway.
    // A submitted capture clears it.
    bool pending_refresh = false;
    bool running = false;
    bool force_key = false;
    bool quit = false;
    bool stall_injected = false;
    // Development fault injection: the open session counts as asking for no input until it is
    // replaced, so the replace-once path of a starved session runs.
    bool starve_injected = false;
    bool rate_dirty = false;
    bool in_flight = false;
    bool session_open = false;
    bool session_is_nvenc = false;
    bool nvenc_fallback_mft = false;
    uint32_t session_caps = 0;
    bool invalidate_pending = false;
    int64_t invalidate_acked_us = 0;
    uint64_t invalidate_seq = 0;
    uint64_t invalidate_done_seq = 0;
    uint32_t invalidate_last_count = 0;
    bool rpi_recovery_due = false;
    // What settings_need_session reads of the open session's bitrate (mirror_rate): whether a new
    // one waits for the next session, and the one it codes at. `session` is the encoder thread's,
    // so rdx_win_encoder_rate_waiting reads these instead.
    bool session_rate_waiting = false;
    uint32_t session_bitrate = 0;
    // The frame-rate cap: 0 for none. The next encode that is not a key frame may start at
    // `cap_next_us` (0 until one started under the cap); `cap_holding` while the pending frame
    // waits for it rather than for the transform or the gate. The level's interval for the open
    // session's picture holds encodes the same way, 0 when the level allows every rate up to
    // kMaxCapFps; the longer of the two is the one in force (`cap_interval`).
    int64_t cap_interval_us = 0;
    int64_t level_interval_us = 0;
    int64_t cap_next_us = 0;
    int64_t last_start_us = 0;
    bool cap_holding = false;
    // The pending frame waits for the closed admission gate (the pace) rather than for the
    // transform: the gate refused it, and no encode has started since.
    bool gate_holding = false;
    // An output callback is running; a stop waits for it alone.
    bool delivering = false;
    // Bumped by every stop, so a frame encoded before a stop is never delivered after it.
    uint64_t epoch = 0;
    uint64_t in_flight_epoch = 0;
    int64_t in_flight_since = 0;
    int64_t in_flight_capture_us = 0;
    bool in_flight_recovery = false;
    uint32_t in_flight_width = 0;
    uint32_t in_flight_height = 0;
    Stats stats{};
    uint32_t timings[kTimingSamples]{};
    size_t timing_count = 0;

    Session session;  // encoder thread only
    uint64_t generations = 0;  // encoder thread only
    // A starved session was replaced and nothing came out since; encoder thread only.
    bool replaced_starved = false;
};

// Encoder thread, under `lock`: copies what settings_need_session reads of the session's bitrate
// into the encoder, as a picture is queued and as a session opens or closes, so that no value of a
// session that is gone survives it. The software transform's bitrate always waits, as there.
void mirror_rate(Encoder& encoder) {
    encoder.session_rate_waiting = encoder.session.is_rate_waiting || encoder.session.is_software;
    encoder.session_bitrate = encoder.session.bitrate;
}

void record_timing(Encoder& encoder, uint32_t micros) {
    encoder.timings[encoder.timing_count % kTimingSamples] = micros;
    ++encoder.timing_count;
}

void summarize(const Encoder& encoder, Stats& stats) {
    const size_t count = std::min(encoder.timing_count, kTimingSamples);
    if (!count) return;
    std::vector<uint32_t> sorted(encoder.timings, encoder.timings + count);
    std::sort(sorted.begin(), sorted.end());
    stats.encode_p50_us = sorted[(count - 1) / 2];
    stats.encode_p90_us = sorted[(count - 1) * 9 / 10];
    stats.encode_max_us = sorted.back();
}

// The least time between encode starts that keeps pictures of `width` x `height` within H.264
// level 6.2 at up to kMaxCapFps frames a second; 0 when the level allows that rate.
int64_t level_interval_us(uint32_t width, uint32_t height) {
    const uint32_t fps = rdx_capture_level_fps(width, height, kMaxCapFps);
    return fps < kMaxCapFps ? (1'000'000 + fps - 1) / fps : 0;
}

// Under `lock`. The interval in force: the cap's or the level's, whichever is longer.
int64_t cap_interval(const Encoder& encoder) {
    return std::max(encoder.cap_interval_us, encoder.level_interval_us);
}

// Under `lock`. When the cap lets the next encode start: on a grid one interval apart, so encodes
// average at most the cap however late each one starts, and never sooner than half an interval
// after the last start (the macOS encoder's rule).
int64_t cap_due(const Encoder& encoder) {
    return encoder.cap_next_us ? encoder.cap_next_us : encoder.last_start_us + cap_interval(encoder);
}

// Under `lock`. How long the cap holds an encode that is not a key or RPI recovery frame; 0 or less
// when it may start now.
int64_t cap_wait(const Encoder& encoder, int64_t now_us) {
    if (!cap_interval(encoder) || encoder.force_key || encoder.rpi_recovery_due) return 0;
    return cap_due(encoder) - now_us;
}

// Under `lock`.
void cap_started(Encoder& encoder, int64_t start_us) {
    const int64_t interval_us = cap_interval(encoder);
    if (interval_us) {
        encoder.cap_next_us = std::max(cap_due(encoder) + interval_us, start_us + interval_us / 2);
    }
    encoder.last_start_us = start_us;
}

HRESULT take_output(Encoder& encoder);

// Handles the closing session's events until `done` holds, the transform fails or `deadline`
// (host time) passes. Output that comes out meanwhile is taken and dropped.
template <typename Done>
void await_session(Encoder& encoder, int64_t deadline, Done done) {
    for (;;) {
        std::deque<Event> events;
        {
            std::lock_guard<std::mutex> guard(encoder.box->lock);
            events.swap(encoder.box->events);
        }
        for (const Event& event : events) {
            if (event.generation != encoder.session.generation) continue;
            if (FAILED(event.status) || event.type == MEError) return;
            if (event.type == METransformHaveOutput && FAILED(take_output(encoder))) return;
            if (done(event.type)) return;
        }
        const int64_t left = deadline - host_time_us();
        if (left <= 0) return;
        WaitForSingleObject(encoder.box->wake, static_cast<DWORD>(left / 1000 + 1));
    }
}

// An asynchronous transform may still be working on a frame from its own work queue, and the
// NVIDIA H.264 transform released then ran that work after its destruction (an access violation
// on a Media Foundation work-queue thread). So it finishes what it holds before it is released.
// The output of a frame it still holds is taken first, since it holds a drain request until then
// (measured: the request itself blocked for 5 s); that wait ends when the frame has been in the
// transform for kStallUs (`stall_at`). Then it is told the stream ended and asked to drain, and
// closing waits for METransformDrainComplete, at most kDrainWaitUs. The run loop is woken
// afterwards for any wake these waits took from it. Returns false for a transform that still holds
// a frame, which is not asked to drain.
bool drain(Encoder& encoder, int64_t stall_at) {
    Session& session = encoder.session;
    if (session.owed_outputs > 0) {
        await_session(encoder, stall_at, [&session](MediaEventType) { return session.owed_outputs == 0; });
    }
    const bool is_emptied = session.owed_outputs == 0;
    if (is_emptied) {
        session.transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        if (SUCCEEDED(session.transform->ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))) {
            await_session(encoder, host_time_us() + kDrainWaitUs,
                          [](MediaEventType type) { return type == METransformDrainComplete; });
        }
    }
    SetEvent(encoder.box->wake);
    return is_emptied;
}

// Every leaked session of the process, across encoders: the driver's limit on encoding sessions is
// the process's, not one encoder's.
std::atomic<uint32_t> g_leaked_total{0};

// A transform that never gave back the frame it holds is wedged, and its own work on that frame may
// still run whenever it does: it is left open for the life of the process, never shut down or
// released, nor is the activation object it came from, and the Media Foundation platform is kept
// started for it, so that work never meets freed memory (and closing makes no further call into a
// transform that may never return). Each costs its memory and, on NVIDIA, one of the driver's
// encoding sessions. They are counted in the statistics, and each is logged with the count so far.
void leave_open(Encoder& encoder) {
    Session& session = encoder.session;
    // Detach gives up the reference without releasing it.
    static_cast<void>(session.transform.Detach());
    static_cast<void>(session.activate.Detach());
    static_cast<void>(rdx_mf::Startup());
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        ++encoder.stats.leaked_sessions;
    }
    // RDX sets no limit of its own on them; the driver's limit on concurrent encoding sessions is the
    // cap, and it is not queryable, so the line names the count and says where the cap lies.
    const uint32_t total = g_leaked_total.fetch_add(1) + 1;
    std::fprintf(stderr,
                 "direct media: a Media Foundation encoder session never gave back a frame and was left "
                 "open; %u left open in this process, and RDX caps none (the driver's own limit on "
                 "encoding sessions is the cap)\n",
                 total);
    std::fflush(stderr);
}

// Shuts down a transform, which has stopped streaming or never streamed, and then the activation
// object it came from.
void shut_down_transform(Session& session) {
    if (session.transform) {
        ComPtr<IMFShutdown> shutdown;
        if (SUCCEEDED(session.transform.As(&shutdown))) shutdown->Shutdown();
    }
    if (session.activate) session.activate->ShutdownObject();
}

// The documented order for an asynchronous transform: drain, end streaming, stop its events,
// shut it down, then shut down the activation object it came from and release both. A transform
// that still holds a frame gets none of these after its events are stopped (leave_open).
void close_session(Encoder& encoder) {
    Session& session = encoder.session;
    int64_t stall_at = 0;
    {
        // A closed session has no frame in flight; nothing drained out of it is delivered.
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.in_flight = false;
        stall_at = encoder.in_flight_since + kStallUs;
    }
    bool is_wedged = false;
    if (session.nvenc) {
        session.nvenc->close();
        session.nvenc.reset();
    }
    if (session.transform && session.streaming) {
        // A synchronous transform does no work between its calls, so it holds nothing to drain.
        is_wedged = !session.is_software && !drain(encoder, stall_at);
        if (!is_wedged) session.transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
    }
    {
        std::lock_guard<std::mutex> guard(encoder.box->lock);
        encoder.box->retired = std::max(encoder.box->retired, session.generation);
        encoder.box->events.clear();
    }
    if (is_wedged) {
        leave_open(encoder);
    } else {
        shut_down_transform(session);
    }
    session = Session{};
    std::lock_guard<std::mutex> guard(encoder.lock);
    encoder.session_open = false;
    encoder.session_is_nvenc = false;
    encoder.session_caps = 0;
    encoder.invalidate_pending = false;
    encoder.invalidate_last_count = 0;
    encoder.invalidate_done_seq = encoder.invalidate_seq;
    encoder.rpi_recovery_due = false;
    encoder.in_flight_recovery = false;
    // No session is open, so no bitrate waits for one: the next session opens at the one set.
    mirror_rate(encoder);
    encoder.settled.notify_all();
}

HRESULT create_processor(Session& session, uint32_t width, uint32_t height) {
    const bool is_bgra = session.is_bgra_444();
    const bool need_vp = !is_bgra || width != session.width || height != session.height;
    HRESULT result = S_OK;
    if (need_vp) {
        result = session.device.As(&session.video_device);
        if (SUCCEEDED(result)) result = session.context.As(&session.video_context);
        if (FAILED(result)) return result;
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC content{};
        content.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        content.InputWidth = width;
        content.InputHeight = height;
        content.OutputWidth = session.width;
        content.OutputHeight = session.height;
        content.Usage = D3D11_VIDEO_USAGE_OPTIMAL_QUALITY;
        result = session.video_device->CreateVideoProcessorEnumerator(&content, &session.enumerator);
        if (FAILED(result)) {
            content.Usage = D3D11_VIDEO_USAGE_OPTIMAL_SPEED;
            result = session.video_device->CreateVideoProcessorEnumerator(&content, &session.enumerator);
        }
        if (SUCCEEDED(result)) {
            result = session.video_device->CreateVideoProcessor(session.enumerator.Get(), 0, &session.processor);
        }
        if (FAILED(result)) return result;
        ComPtr<ID3D11VideoContext1> video_context1;
        bool color_space_set = false;
        if (SUCCEEDED(session.video_context.As(&video_context1))) {
            const DXGI_COLOR_SPACE_TYPE in_cs = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            const DXGI_COLOR_SPACE_TYPE out_cs = is_bgra
                                                     ? DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                                                     : DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
            const DXGI_FORMAT out_fmt = is_bgra ? DXGI_FORMAT_B8G8R8A8_UNORM : DXGI_FORMAT_NV12;
            ComPtr<ID3D11VideoProcessorEnumerator1> enumerator1;
            BOOL supported = TRUE;
            if (SUCCEEDED(session.enumerator.As(&enumerator1))) {
                if (FAILED(enumerator1->CheckVideoProcessorFormatConversion(
                        DXGI_FORMAT_B8G8R8A8_UNORM, in_cs, out_fmt, out_cs, &supported))) {
                    supported = FALSE;
                }
            }
            if (supported) {
                video_context1->VideoProcessorSetStreamColorSpace1(session.processor.Get(), 0, in_cs);
                video_context1->VideoProcessorSetOutputColorSpace1(session.processor.Get(), out_cs);
                color_space_set = true;
            }
        }
        if (!color_space_set) {
            D3D11_VIDEO_PROCESSOR_COLOR_SPACE input_space{};
            input_space.RGB_Range = 0;
            D3D11_VIDEO_PROCESSOR_COLOR_SPACE output_space{};
            if (is_bgra) {
                output_space.RGB_Range = 0;
            } else {
                // sRGB desktop pixels in full range become BT.709 limited-range YCbCr, as the SPS VUI says.
                output_space.YCbCr_Matrix = 1;
                output_space.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
            }
            session.video_context->VideoProcessorSetStreamColorSpace(session.processor.Get(), 0, &input_space);
            session.video_context->VideoProcessorSetOutputColorSpace(session.processor.Get(), &output_space);
        }
        session.video_context->VideoProcessorSetStreamFrameFormat(session.processor.Get(), 0,
                                                                  D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        session.video_context->VideoProcessorSetStreamAutoProcessingMode(session.processor.Get(), 0, FALSE);
        // The whole (even-cropped) texture is scaled onto the whole picture: with equal sizes it is a copy.
        const RECT source{0, 0, static_cast<LONG>(session.in_width), static_cast<LONG>(session.in_height)};
        const RECT target{0, 0, static_cast<LONG>(session.width), static_cast<LONG>(session.height)};
        session.video_context->VideoProcessorSetStreamSourceRect(session.processor.Get(), 0, TRUE, &source);
        session.video_context->VideoProcessorSetStreamDestRect(session.processor.Get(), 0, TRUE, &target);
        session.video_context->VideoProcessorSetOutputTargetRect(session.processor.Get(), TRUE, &target);
    }
    D3D11_TEXTURE2D_DESC surface{};
    surface.Width = session.width;
    surface.Height = session.height;
    surface.MipLevels = 1;
    surface.ArraySize = 1;
    surface.Format = is_bgra ? DXGI_FORMAT_B8G8R8A8_UNORM : DXGI_FORMAT_NV12;
    surface.SampleDesc.Count = 1;
    surface.Usage = D3D11_USAGE_DEFAULT;
    surface.BindFlags = is_bgra ? (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE) : D3D11_BIND_RENDER_TARGET;
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC view{};
    view.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
    for (uint32_t index = 0; index < kNv12Surfaces && SUCCEEDED(result); ++index) {
        result = session.device->CreateTexture2D(&surface, nullptr, &session.surfaces[index]);
        if (SUCCEEDED(result) && need_vp) {
            result = session.video_device->CreateVideoProcessorOutputView(
                session.surfaces[index].Get(), session.enumerator.Get(), &view, &session.outputs[index]);
        }
    }
    if (SUCCEEDED(result) && session.is_software) {
        surface.Usage = D3D11_USAGE_STAGING;
        surface.BindFlags = 0;
        surface.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        result = session.device->CreateTexture2D(&surface, nullptr, &session.readback);
    }
    return result;
}

// The mean bit rate a Media Foundation transform is given for `bitrate_bps`.
uint32_t transform_bitrate(uint32_t bitrate_bps) { return std::min(bitrate_bps, kMaxTransformBitrate); }

// Applies best-effort 250 ms VBV buffer size and 1.25x peak bitrate cap so keyframes and scene
// cuts do not burst past proxy TCP buffers. Transforms that do not implement these properties
// ignore them without failing configuration.
void apply_vbv_limits(ICodecAPI* codec, uint32_t mean_bitrate) {
    const uint32_t vbv_bytes = std::max<uint32_t>(mean_bitrate / 32u, 16384u);
    const uint32_t max_bitrate = static_cast<uint32_t>(
        std::min<uint64_t>(static_cast<uint64_t>(mean_bitrate) * 5u / 4u, kMaxTransformBitrate));
    (void)set_codec(codec, CODECAPI_AVEncCommonBufferSize, vbv_bytes);
    (void)set_codec(codec, CODECAPI_AVEncCommonMaxBitRate, max_bitrate);
}

HRESULT configure_codec(Session& session, const Config& config) {
    set_codec(session.codec.Get(), CODECAPI_AVEncCommonRateControlMode,
              (config.flags & kFlagCbr) ? eAVEncCommonRateControlMode_CBR
                                        : eAVEncCommonRateControlMode_LowDelayVBR);
    HRESULT result = set_codec_bool(session.codec.Get(), CODECAPI_AVLowLatencyMode, true);
    if (FAILED(result)) return result;
    set_codec(session.codec.Get(), CODECAPI_AVEncMPVGOPSize, kGopFrames);
    // Some encoders have no B-frame setting; low-latency mode already sends none.
    set_codec(session.codec.Get(), CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    // Favor better quality-per-bit at <=60 fps / <8 Mbps WAN bitrates where the MFT supports it.
    const uint32_t qvs = (config.expected_fps <= 60 && config.bitrate_bps < 8'000'000) ? 50u : 33u;
    set_codec(session.codec.Get(), CODECAPI_AVEncCommonQualityVsSpeed, qvs);
    // Enable MFT Long-Term Reference (LTR) buffer control for IDR-free packet-loss recovery (RPI)
    // on hardware H.264/HEVC transforms that support mark/use LTR properties.
    session.mft_ltr_enabled = false;
    if (!session.is_software && (session.codec_id == kCodecH264 || session.codec_id == kCodecHevc)) {
        const uint32_t ltr_control = kMftLtrTrustMode | kMftLtrSlots;
        if (session.codec->IsSupported(&CODECAPI_AVEncVideoLTRBufferControl) == S_OK &&
            session.codec->IsSupported(&CODECAPI_AVEncVideoMarkLTRFrame) == S_OK &&
            session.codec->IsSupported(&CODECAPI_AVEncVideoUseLTRFrame) == S_OK &&
            SUCCEEDED(set_codec(session.codec.Get(), CODECAPI_AVEncVideoLTRBufferControl, ltr_control))) {
            session.mft_ltr_enabled = true;
        }
    }
    const uint32_t mean_bitrate = transform_bitrate(config.bitrate_bps);
    result = set_codec(session.codec.Get(), CODECAPI_AVEncCommonMeanBitRate, mean_bitrate);
    if (FAILED(result)) return result;
    apply_vbv_limits(session.codec.Get(), mean_bitrate);
    if (config.max_qp) result = set_codec(session.codec.Get(), CODECAPI_AVEncVideoMaxQP, config.max_qp);
    session.bitrate = mean_bitrate;
    session.max_qp = config.max_qp;
    return result;
}

HRESULT set_types(Session& session, const Config& config) {
    ComPtr<IMFMediaType> output;
    HRESULT result = rdx_mf::CreateMediaType(&output);
    if (FAILED(result)) return result;
    output->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    output->SetGUID(MF_MT_SUBTYPE, subtype_of(session.codec_id));
    output->SetUINT32(MF_MT_AVG_BITRATE, transform_bitrate(config.bitrate_bps));
    output->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    // AV1 takes no profile here: the transforms code Main, 8-bit 4:2:0, from NV12 by default.
    if (session.codec_id != kCodecAv1) {
        output->SetUINT32(MF_MT_MPEG2_PROFILE, session.codec_id == kCodecHevc
                                                   ? static_cast<UINT32>(eAVEncH265VProfile_Main_420_8)
                                                   : static_cast<UINT32>(eAVEncH264VProfile_High));
    }
    output->SetUINT32(MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709);
    output->SetUINT32(MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_sRGB);
    output->SetUINT32(MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709);
    output->SetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235);
    // The hint, lowered for a picture too large for level 6.2 at it, so the transform takes the type
    // and its stream stays within the level. HEVC level 6.2 and AV1 level 6.3 allow the same luma
    // sample rate and picture size as H.264's, so the one rule holds all three codecs.
    const uint32_t frame_rate = rdx_capture_level_fps(session.width, session.height, config.expected_fps);
    MFSetAttributeSize(output.Get(), MF_MT_FRAME_SIZE, session.width, session.height);
    MFSetAttributeRatio(output.Get(), MF_MT_FRAME_RATE, frame_rate, 1);
    MFSetAttributeRatio(output.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
    result = session.transform->SetOutputType(session.output_stream, output.Get(), 0);
    if (FAILED(result)) {
        output->SetUINT32(MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709);
        result = session.transform->SetOutputType(session.output_stream, output.Get(), 0);
    }
    if (FAILED(result)) return result;
    ComPtr<IMFMediaType> input;
    for (DWORD index = 0;; ++index) {
        ComPtr<IMFMediaType> candidate;
        if (FAILED(session.transform->GetInputAvailableType(session.input_stream, index, &candidate))) break;
        GUID subtype{};
        if (SUCCEEDED(candidate->GetGUID(MF_MT_SUBTYPE, &subtype)) && subtype == MFVideoFormat_NV12) {
            input = candidate;
            break;
        }
    }
    if (!input) {
        result = rdx_mf::CreateMediaType(&input);
        if (FAILED(result)) return result;
        input->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        input->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
    }
    MFSetAttributeSize(input.Get(), MF_MT_FRAME_SIZE, session.width, session.height);
    MFSetAttributeRatio(input.Get(), MF_MT_FRAME_RATE, frame_rate, 1);
    input->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    // The software transform's pictures are read back with rows of exactly the picture's width.
    if (session.is_software) input->SetUINT32(MF_MT_DEFAULT_STRIDE, session.width);
    return session.transform->SetInputType(session.input_stream, input.Get(), 0);
}

void read_header(Session& session) {
    ComPtr<IMFMediaType> current;
    if (FAILED(session.transform->GetOutputCurrentType(session.output_stream, &current))) return;
    UINT32 size = 0;
    if (FAILED(current->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) || !size) return;
    session.header.resize(size);
    if (FAILED(current->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, session.header.data(), size, nullptr))) {
        session.header.clear();
    }
}

// Microsoft's software H.264 transform, made by its class id so that no other software encoder
// registered on the computer is ever taken. It is synchronous and not Direct3D-aware: it gets no
// device manager, and it raises no events, so the session has no callback.
HRESULT activate_software(Session& session) {
    if (session.codec_id != kCodecH264) return MF_E_TOPO_CODEC_NOT_FOUND;
    ComPtr<IMFTransform> transform;
    HRESULT result = CoCreateInstance(CLSID_MSH264EncoderMFT, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&transform));
    if (SUCCEEDED(result)) result = transform.As(&session.codec);
    if (FAILED(result)) return result;
    session.transform = transform;
    DWORD input_id = 0, output_id = 0;
    if (SUCCEEDED(session.transform->GetStreamIDs(1, &input_id, 1, &output_id))) {
        session.input_stream = input_id;
        session.output_stream = output_id;
    }
    return S_OK;
}

HRESULT activate_transform(Session& session, const std::shared_ptr<Mailbox>& box) {
    if (session.is_software) return activate_software(session);
    const auto encoders = hardware_encoders(device_vendor(session.device.Get()), session.codec_id);
    HRESULT result = MF_E_TOPO_CODEC_NOT_FOUND;
    for (const auto& activate : encoders) {
        ComPtr<IMFTransform> transform;
        ComPtr<IMFAttributes> attributes;
        UINT32 is_async = 0;
        result = activate->ActivateObject(IID_PPV_ARGS(&transform));
        if (SUCCEEDED(result)) result = transform->GetAttributes(&attributes);
        if (SUCCEEDED(result)) result = attributes->GetUINT32(MF_TRANSFORM_ASYNC, &is_async);
        if (SUCCEEDED(result) && !is_async) result = MF_E_UNSUPPORTED_D3D_TYPE;
        if (SUCCEEDED(result)) result = attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
        if (SUCCEEDED(result)) {
            result = transform->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER,
                                               reinterpret_cast<ULONG_PTR>(session.manager.Get()));
        }
        if (SUCCEEDED(result)) result = transform.As(&session.codec);
        if (SUCCEEDED(result)) {
            session.activate = activate;
            session.transform = transform;
            break;
        }
        activate->ShutdownObject();
    }
    if (FAILED(result)) return result;
    DWORD input_id = 0, output_id = 0;
    if (SUCCEEDED(session.transform->GetStreamIDs(1, &input_id, 1, &output_id))) {
        session.input_stream = input_id;
        session.output_stream = output_id;
    }
    ComPtr<IMFMediaEventGenerator> generator;
    result = session.transform.As(&generator);
    if (FAILED(result)) return result;
    session.callback.Attach(new (std::nothrow) EventCallback(box, generator, session.generation));
    return session.callback ? S_OK : E_OUTOFMEMORY;
}

// Activates the transform on the session's device manager and configures it for `config`, as far
// as it goes without streaming: the steps a session of the codec must get through, and all that the
// codec probe of rdx_win_encoder_codecs asks of one.
HRESULT configure_transform(Session& session, const std::shared_ptr<Mailbox>& box, const Config& config) {
    HRESULT result = activate_transform(session, box);
    if (SUCCEEDED(result)) result = configure_codec(session, config);
    if (SUCCEEDED(result)) result = set_types(session, config);
    return result;
}

// Codecs whose transform failed to open a session in this process; rdx_win_encoder_codecs leaves
// them out from then on. Never H.264, which every host encodes.
std::atomic<uint32_t> g_refused_codecs{0};

// A session of a codec other than H.264 that its transform could not open says the transform
// does not encode it here, whatever the enumeration said, unless the device went away under it.
void refuse_codec(const Session& session, HRESULT result) {
    if (session.codec_id == kCodecH264 || !session.device || FAILED(session.device->GetDeviceRemovedReason())) {
        return;
    }
    const uint32_t bit = codec_bit(session.codec_id);
    if (g_refused_codecs.fetch_or(bit) & bit) return;
    std::fprintf(stderr,
                 "direct media: the encoder failed to open a session of codec %u (0x%08lx); "
                 "later sessions of this process do not offer it\n",
                 session.codec_id, static_cast<unsigned long>(result));
    std::fflush(stderr);
}

HRESULT start_transform(Session& session, const std::shared_ptr<Mailbox>& box, const Config& config) {
    HRESULT result = configure_transform(session, box, config);
    MFT_OUTPUT_STREAM_INFO info{};
    if (SUCCEEDED(result)) result = session.transform->GetOutputStreamInfo(session.output_stream, &info);
    if (FAILED(result)) return result;
    session.provides_samples =
        (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
    session.output_size = std::max<DWORD>(info.cbSize, session.width * session.height * 3 / 2);
    read_header(session);
    if (session.callback) session.callback->arm();
    result = session.transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    session.streaming = SUCCEEDED(result);
    if (SUCCEEDED(result)) result = session.transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    // A synchronous transform asks for nothing: it takes a frame whenever it owes no output.
    if (SUCCEEDED(result) && session.is_software) session.need_input = 1;
    return result;
}

HRESULT open_session(Encoder& encoder, ComPtr<ID3D11Device> device, uint32_t width, uint32_t height,
                     const Config& config) {
    Session& session = encoder.session;
    session.generation = ++encoder.generations;
    session.codec_id = config.codec;
    session.is_software = (config.flags & kFlagSoftware) != 0;
    session.device = std::move(device);
    session.device->GetImmediateContext(&session.context);
    // NV12 needs even dimensions; an odd last row or column is cropped.
    session.in_width = width & ~1u;
    session.in_height = height & ~1u;
    session.width = (config.output_width ? config.output_width : width) & ~1u;
    session.height = (config.output_height ? config.output_height : height) & ~1u;
    if (session.in_width < 2 || session.in_height < 2 || session.width < 2 || session.height < 2) {
        return E_INVALIDARG;
    }
    const bool want_nvenc = !session.is_software && !(config.flags & kFlagForceMft) && !g_force_mft.load() &&
                            device_vendor(session.device.Get()) == kVendorNvidia && rdx_nvenc::available();
    if (session.codec_id == kCodecHevc444 && !want_nvenc) {
        return MF_E_TOPO_CODEC_NOT_FOUND;
    }
    HRESULT result = create_processor(session, width, height);
    if (FAILED(result)) return result;

    if (want_nvenc) {
        ID3D11Texture2D* raw_surfaces[kNv12Surfaces]{};
        for (uint32_t i = 0; i < kNv12Surfaces; ++i) raw_surfaces[i] = session.surfaces[i].Get();
        const uint32_t frame_rate = rdx_capture_level_fps(session.width, session.height, config.expected_fps);
        rdx_nvenc::OpenParams nv{};
        nv.device = session.device.Get();
        nv.surfaces = raw_surfaces;
        nv.surface_count = kNv12Surfaces;
        nv.codec = session.codec_id;
        nv.width = session.width;
        nv.height = session.height;
        nv.max_width = std::max(session.width, session.in_width);
        nv.max_height = std::max(session.height, session.in_height);
        nv.bitrate_bps = transform_bitrate(config.bitrate_bps);
        nv.frame_rate = frame_rate;
        nv.max_qp = config.max_qp;
        nv.flags = config.flags;

        auto nvenc = std::make_unique<rdx_nvenc::NvencSession>();
        if (nvenc->open(nv)) {
            session.nvenc = std::move(nvenc);
            session.is_nvenc = true;
            session.need_input = 1;
            session.bitrate = session.nvenc->bitrate();
            session.expected_fps = session.nvenc->frame_rate();
            session.max_qp = session.nvenc->max_qp();
            session.header = session.nvenc->header();
            {
                std::lock_guard<std::mutex> guard(encoder.lock);
                encoder.nvenc_fallback_mft = false;
            }
            return S_OK;
        }
        // NVENC refused this session: HEVC 4:4:4 has no MFT path; other codecs fall back to MFT.
        if (session.codec_id == kCodecHevc444) {
            refuse_codec(session, E_FAIL);
            return E_FAIL;
        }
        {
            std::lock_guard<std::mutex> guard(encoder.lock);
            encoder.nvenc_fallback_mft = true;
        }
    }

    // Only a hardware transform reads the device, through the device manager.
    UINT token = 0;
    if (!session.is_software) {
        result = rdx_mf::CreateDXGIDeviceManager(&token, &session.manager);
        if (SUCCEEDED(result)) result = session.manager->ResetDevice(session.device.Get(), token);
    }
    if (FAILED(result)) return result;
    // The processor and the device manager are the device's, whatever the codec; what fails from
    // here on is the codec's transform.
    result = start_transform(session, encoder.box, config);
    if (FAILED(result)) refuse_codec(session, result);
    return result;
}

void reset_ring(Encoder& encoder) {
    for (auto& slot : encoder.ring) {
        slot.src_texture.Reset();
        slot.src_mutex.Reset();
        slot.enc_texture.Reset();
        slot.enc_mutex.Reset();
    }
    encoder.newest_slot = 0;
    encoder.has_newest_frame = false;
    encoder.encode_in_use_slot = -1;
    // Do NOT clear `write_in_use_slot` or `active_write_*`: an in-flight producer write still
    // holds that texture/mutex until commit/abort, which detects the generation mismatch cleanly.
    ++encoder.newest_generation;
    encoder.newest_dirty_rects.clear();
    encoder.staging.Reset();
}

void fail(Encoder& encoder, int32_t status) {
    encoder.replaced_starved = false;
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.running = false;
        encoder.pending = false;
        encoder.pending_refresh = false;
        encoder.cap_holding = false;
        encoder.gate_holding = false;
        encoder.in_flight = false;
        encoder.in_flight_recovery = false;
        encoder.rpi_recovery_due = false;
        encoder.stall_injected = false;
        encoder.starve_injected = false;
        ++encoder.stats.failures;
        if (status == kStatusStalled) ++encoder.stats.stalls;
        // A texture of a removed device can never be encoded, nor its session reopened: running
        // again waits for capture's first texture of its new device instead of failing again.
        const bool removed =
            (encoder.device && FAILED(encoder.device->GetDeviceRemovedReason())) ||
            (encoder.source_device && FAILED(encoder.source_device->GetDeviceRemovedReason()));
        if (removed) {
            reset_ring(encoder);
            encoder.source_context.Reset();
            encoder.source_device.Reset();
            encoder.device_context.Reset();
            encoder.device.Reset();
            encoder.is_decoupled.store(false, std::memory_order_release);
            encoder.newest_width = 0;
            encoder.newest_height = 0;
        }
    }
    // Reported before the session is closed, which can wait for the frame the transform holds and
    // then for the transform's own calls, so the host's fallback does not wait for that.
    encoder.failure(encoder.context, status);
    close_session(encoder);
}

// The output of the frame in flight, counted and delivered unless the encoder stopped meanwhile (or a
// stall is injected, which leaves the frame in flight for the watchdog). Output that comes when no
// frame is in flight (one a closing or failed session gave back) is neither.
void deliver_frame(Encoder& encoder, const uint8_t* bytes, size_t length, bool key, int64_t encoded_us) {
    const Session& session = encoder.session;
    bool deliver = false;
    bool recovery = false;
    int64_t capture_us = 0;
    uint32_t width = 0, height = 0;
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        if (encoder.in_flight && !encoder.stall_injected) {
            encoder.in_flight = false;
            recovery = encoder.in_flight_recovery;
            encoder.in_flight_recovery = false;
            ++encoder.stats.encoded;
            if (key) ++encoder.stats.key_frames;
            record_timing(encoder, static_cast<uint32_t>(
                std::clamp<int64_t>(encoded_us - encoder.in_flight_since, 0, UINT32_MAX)));
            deliver = encoder.running && encoder.in_flight_epoch == encoder.epoch;
            encoder.delivering = deliver;
            capture_us = encoder.in_flight_capture_us;
            width = encoder.in_flight_width;
            height = encoder.in_flight_height;
        }
    }
    if (deliver) {
        encoder.replaced_starved = false;
        const int32_t output_flags = (key ? rdx_win_enc::kOutputFlagKey : 0) |
                                     (recovery ? rdx_win_enc::kOutputFlagRecovery : 0);
        encoder.output(encoder.context, bytes, length, output_flags, session.header.data(), session.header.size(),
                       capture_us, encoded_us, width, height, session.codec_id);
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.delivering = false;
        encoder.settled.notify_all();
    }
}

// One access unit from the transform, delivered unless the encoder stopped meanwhile.
HRESULT take_output(Encoder& encoder) {
    Session& session = encoder.session;
    for (int renegotiated = 0;; ++renegotiated) {
        MFT_OUTPUT_DATA_BUFFER buffer{};
        buffer.dwStreamID = session.output_stream;
        ComPtr<IMFSample> allocated;
        if (!session.provides_samples) {
            if (!session.output_sample || !session.output_buffer || session.output_capacity < session.output_size) {
                session.output_sample.Reset();
                session.output_buffer.Reset();
                session.output_capacity = 0;
                ComPtr<IMFSample> created_sample;
                ComPtr<IMFMediaBuffer> created_buffer;
                HRESULT result = rdx_mf::CreateSample(&created_sample);
                if (SUCCEEDED(result)) result = rdx_mf::CreateMemoryBuffer(session.output_size, &created_buffer);
                if (SUCCEEDED(result)) result = created_sample->AddBuffer(created_buffer.Get());
                if (FAILED(result)) return result;
                session.output_sample = std::move(created_sample);
                session.output_buffer = std::move(created_buffer);
                session.output_capacity = session.output_size;
            }
            DWORD buffer_count = 0;
            ComPtr<IMFMediaBuffer> attached;
            if (FAILED(session.output_sample->GetBufferCount(&buffer_count)) || buffer_count != 1 ||
                FAILED(session.output_sample->GetBufferByIndex(0, &attached)) ||
                attached.Get() != session.output_buffer.Get()) {
                session.output_sample->RemoveAllBuffers();
                HRESULT result = session.output_sample->AddBuffer(session.output_buffer.Get());
                if (FAILED(result)) return result;
            }
            session.output_buffer->SetCurrentLength(0);
            session.output_sample->DeleteAllItems();
            allocated = session.output_sample;
            buffer.pSample = allocated.Get();
        }
        DWORD status = 0;
        HRESULT result = session.transform->ProcessOutput(0, 1, &buffer, &status);
        if (buffer.pEvents) buffer.pEvents->Release();
        ComPtr<IMFSample> sample;
        if (session.provides_samples) sample.Attach(buffer.pSample);
        else sample = allocated;
        if (result == MF_E_TRANSFORM_STREAM_CHANGE && renegotiated == 0) {
            ComPtr<IMFMediaType> type;
            result = session.transform->GetOutputAvailableType(session.output_stream, 0, &type);
            if (SUCCEEDED(result)) result = session.transform->SetOutputType(session.output_stream, type.Get(), 0);
            if (FAILED(result)) return result;
            MFT_OUTPUT_STREAM_INFO info{};
            if (SUCCEEDED(session.transform->GetOutputStreamInfo(session.output_stream, &info))) {
                session.output_size = std::max<DWORD>(session.output_size, info.cbSize);
            }
            read_header(session);
            continue;
        }
        // S_FALSE: the transform has nothing to give until it takes more input.
        if (result == MF_E_TRANSFORM_NEED_MORE_INPUT) return S_FALSE;
        if (FAILED(result)) return result;
        if (!sample) return E_UNEXPECTED;
        if (session.owed_outputs) --session.owed_outputs;
        if (session.header.empty()) read_header(session);
        ComPtr<IMFMediaBuffer> contiguous;
        result = sample->ConvertToContiguousBuffer(&contiguous);
        BYTE* bytes = nullptr;
        DWORD length = 0;
        if (SUCCEEDED(result)) result = contiguous->Lock(&bytes, nullptr, &length);
        if (FAILED(result)) return result;
        const bool key = MFGetAttributeUINT32(sample.Get(), MFSampleExtension_CleanPoint, 0) != 0;
        deliver_frame(encoder, bytes, length, key, host_time_us());
        contiguous->Unlock();
        return S_OK;
    }
}

// The hardware transform accepts a new QP cap mid-stream but keeps encoding with the one it
// was created with (measured on the NVIDIA H.264 encoder), so a new cap needs a new session,
// whose first frame is an IDR. A new cap therefore waits for the next key frame, which never
// costs an extra one: the recovery key frame of §7.6 rule 3 carries its raised cap, and the
// restore that follows it waits too. A cap only binds when the bitrate is starved, so a lower
// cap waiting for a key frame leaves text at the healthy bitrate's own QP meanwhile. A new mean
// bit rate that the open session cannot take mid-stream waits for the next key frame the same way;
// the software transform's always does, also before an encode has found it waiting, so a key frame
// asked for with it (§7.6 rule 3's SetBitrate and recovery) carries it.
bool settings_need_session(Encoder& encoder, const Config& config) {
    const Session& session = encoder.session;
    if (session.is_nvenc) {
        if (!session.is_rate_waiting) return false;
        const uint32_t frame_rate = rdx_capture_level_fps(session.width, session.height, config.expected_fps);
        const bool differs = transform_bitrate(config.bitrate_bps) != session.bitrate ||
                             frame_rate != session.expected_fps || config.max_qp != session.max_qp;
        if (!differs) return false;
        std::lock_guard<std::mutex> guard(encoder.lock);
        return encoder.force_key;
    }
    const bool is_rate_waiting =
        (session.is_rate_waiting || session.is_software) && transform_bitrate(config.bitrate_bps) != session.bitrate;
    if (!session.transform || (config.max_qp == session.max_qp && !is_rate_waiting)) return false;
    std::lock_guard<std::mutex> guard(encoder.lock);
    return encoder.force_key;
}

// The converted picture `index` as the transform takes it. A hardware transform reads the NV12
// surface itself on the GPU. The software transform is not Direct3D-aware: the surface is copied
// to the staging texture, whose Map waits for the conversion, and read into memory row by row
// without the texture's row padding (the interleaved chroma rows follow the luma rows, one luma
// plane of the row pitch on in the mapped texture).
HRESULT input_buffer(Session& session, uint32_t index, ComPtr<IMFMediaBuffer>& buffer) {
    if (!session.is_software) {
        HRESULT result = rdx_mf::CreateDXGISurfaceBuffer(__uuidof(ID3D11Texture2D), session.surfaces[index].Get(), 0,
                                                         FALSE, &buffer);
        ComPtr<IMF2DBuffer> planar;
        DWORD length = 0;
        if (SUCCEEDED(result) && SUCCEEDED(buffer.As(&planar)) && SUCCEEDED(planar->GetContiguousLength(&length))) {
            buffer->SetCurrentLength(length);
        }
        return result;
    }
    session.context->CopyResource(session.readback.Get(), session.surfaces[index].Get());
    D3D11_MAPPED_SUBRESOURCE mapped{};
    HRESULT result = session.context->Map(session.readback.Get(), 0, D3D11_MAP_READ, 0, &mapped);
    if (FAILED(result)) return result;
    const size_t width = session.width;
    const size_t rows = static_cast<size_t>(session.height) * 3 / 2;
    const DWORD length = static_cast<DWORD>(width * rows);
    BYTE* bytes = nullptr;
    result = rdx_mf::CreateMemoryBuffer(length, &buffer);
    if (SUCCEEDED(result)) result = buffer->Lock(&bytes, nullptr, nullptr);
    if (SUCCEEDED(result)) {
        const auto* source = static_cast<const uint8_t*>(mapped.pData);
        for (size_t row = 0; row < rows; ++row) {
            std::memcpy(bytes + row * width, source + row * mapped.RowPitch, width);
        }
        buffer->Unlock();
        result = buffer->SetCurrentLength(length);
    }
    session.context->Unmap(session.readback.Get(), 0);
    return result;
}

// A synchronous transform raises no events: the output it owes for the frame it took is asked
// for at once, and it then takes the next frame. One that keeps a frame back without output is
// left in flight, which the watchdog ends as a stall.
HRESULT pull_output(Encoder& encoder) {
    Session& session = encoder.session;
    HRESULT result = S_OK;
    while (session.owed_outputs > 0 && result == S_OK) result = take_output(encoder);
    if (SUCCEEDED(result)) session.need_input = 1;
    return result;
}

// The software transform refuses input while it holds output it owes no frame (none has been seen
// to). Nothing is in flight to own that output, so take_output drops it; the frame it refused is
// then tried again as a key frame, so the viewer needs nothing the dropped output carried.
HRESULT drain_software(Encoder& encoder) {
    Session& session = encoder.session;
    HRESULT result = S_OK;
    for (uint32_t taken = 0; taken < kMaxDrained && result == S_OK; ++taken) result = take_output(encoder);
    if (FAILED(result)) return result;
    session.owed_outputs = 0;
    session.need_input = 1;
    return S_OK;
}

// Scales capture-space dirty rects into encoded picture coordinates when the video processor
// resizes the frame; copies directly when sizes match.
void copy_scaled_dirty_rects(const std::vector<RECT>& src, uint32_t src_w, uint32_t src_h,
                             uint32_t dst_w, uint32_t dst_h, std::vector<RECT>& out) {
    out.clear();
    if (src.empty() || src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0) return;
    out.reserve(src.size());
    for (const RECT& r : src) {
        if (r.right <= r.left || r.bottom <= r.top) continue;
        if (src_w == dst_w && src_h == dst_h) {
            out.push_back(r);
        } else {
            RECT s{};
            s.left = static_cast<LONG>((static_cast<int64_t>(std::max<LONG>(0, r.left)) * dst_w) / src_w);
            s.top = static_cast<LONG>((static_cast<int64_t>(std::max<LONG>(0, r.top)) * dst_h) / src_h);
            s.right = static_cast<LONG>((static_cast<int64_t>(std::min<LONG>(static_cast<LONG>(src_w), r.right)) * dst_w + src_w - 1) / src_w);
            s.bottom = static_cast<LONG>((static_cast<int64_t>(std::min<LONG>(static_cast<LONG>(src_h), r.bottom)) * dst_h + src_h - 1) / src_h);
            if (s.right > s.left && s.bottom > s.top) out.push_back(s);
        }
    }
}

// Under `lock`, with the newest texture the size the session was opened for. Queues the newest
// ring slot's picture for the encode about to start, converting to NV12 (or BGRA for HEVC 4:4:4)
// surface `index`. A rate change is applied first.
HRESULT queue_picture(Encoder& encoder, std::unique_lock<std::mutex>& guard, uint32_t index,
                      std::vector<RECT>& dirty_out) {
    Session& session = encoder.session;
    const uint32_t read_slot = encoder.newest_slot % kSharedRingSlots;
    ComPtr<ID3D11Texture2D> source = encoder.ring[read_slot].enc_texture;
    if (!encoder.has_newest_frame || !source) return E_UNEXPECTED;
    const bool rate_dirty = encoder.rate_dirty;
    const Config rate_config = encoder.config;
    encoder.rate_dirty = false;
    ComPtr<IDXGIKeyedMutex> enc_mutex = encoder.ring[read_slot].enc_mutex;
    const bool keyed = encoder.is_decoupled.load(std::memory_order_acquire) && enc_mutex != nullptr;
    const uint64_t read_generation = encoder.newest_generation;
    copy_scaled_dirty_rects(encoder.newest_dirty_rects, encoder.newest_width, encoder.newest_height,
                            session.width, session.height, dirty_out);
    encoder.encode_in_use_slot = static_cast<int32_t>(read_slot);
    guard.unlock();

    bool has_new_caps = false;
    uint32_t new_caps = 0;
    const uint32_t mean_bitrate = transform_bitrate(rate_config.bitrate_bps);
    if (session.is_nvenc) {
        if (rate_dirty) {
            const uint32_t frame_rate = rdx_capture_level_fps(session.width, session.height, rate_config.expected_fps);
            const uint32_t max_qp = rate_config.max_qp;
            if (mean_bitrate != session.bitrate || frame_rate != session.expected_fps || max_qp != session.max_qp) {
                if (session.nvenc->reconfigure(mean_bitrate, frame_rate, max_qp)) {
                    session.bitrate = mean_bitrate;
                    session.expected_fps = frame_rate;
                    session.max_qp = max_qp;
                    session.is_rate_waiting = false;
                    uint32_t caps = rdx_win_enc::kCapNvenc;
                    if (session.nvenc->gdr_enabled()) caps |= rdx_win_enc::kCapGdr;
                    if (session.nvenc->rpi_enabled()) caps |= rdx_win_enc::kCapRpi;
                    new_caps = caps;
                    has_new_caps = true;
                } else {
                    session.is_rate_waiting = true;
                }
            }
        }
    } else if (rate_dirty && mean_bitrate != session.bitrate) {
        session.is_rate_waiting =
            session.is_software ||
            FAILED(set_codec(session.codec.Get(), CODECAPI_AVEncCommonMeanBitRate, mean_bitrate));
        if (!session.is_rate_waiting) {
            session.bitrate = mean_bitrate;
            apply_vbv_limits(session.codec.Get(), mean_bitrate);
        }
    }

    HRESULT converted = S_OK;
    bool acquired = false;
    if (keyed) {
        if (enc_mutex->AcquireSync(0, 100) != S_OK) {
            converted = E_FAIL;
        } else {
            acquired = true;
        }
    }
    if (SUCCEEDED(converted)) {
        if (session.is_bgra_444() && !session.processor) {
            session.context->CopyResource(session.surfaces[index].Get(), source.Get());
        } else {
            if (session.input_generation != read_generation) {
                for (auto& view : session.ring_inputs) view.Reset();
                session.input_generation = read_generation;
            }
            if (!session.ring_inputs[read_slot]) {
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC view{};
                view.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
                converted = session.video_device->CreateVideoProcessorInputView(
                    source.Get(), session.enumerator.Get(), &view, &session.ring_inputs[read_slot]);
            }
            if (SUCCEEDED(converted)) {
                D3D11_VIDEO_PROCESSOR_STREAM stream{};
                stream.Enable = TRUE;
                stream.pInputSurface = session.ring_inputs[read_slot].Get();
                converted = session.video_context->VideoProcessorBlt(
                    session.processor.Get(), session.outputs[index].Get(), 0, 1, &stream);
            }
        }
        if (acquired) {
            enc_mutex->ReleaseSync(0);
        }
        if (SUCCEEDED(converted)) {
            session.context->Flush();
        }
    }
    enc_mutex.Reset();
    source.Reset();

    guard.lock();
    if (encoder.encode_in_use_slot == static_cast<int32_t>(read_slot)) {
        encoder.encode_in_use_slot = -1;
    }
    if (has_new_caps) {
        encoder.session_caps = new_caps;
    }
    mirror_rate(encoder);
    return converted;
}

// Starts an encode of the pending buffer when running, nothing is in flight, the transform
// wants input and the admission gate is open. A session of another size, device, codec or
// waiting QP cap or bitrate is replaced first, so the encode is the new session's key frame. A
// software transform that refuses the frame is drained and given it once more (`may_drain`).
HRESULT try_encode(Encoder& encoder, bool may_drain = true) {
    Session& session = encoder.session;
    ComPtr<ID3D11Device> device;
    uint32_t width = 0, height = 0;
    Config config{};
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        if (!encoder.running || encoder.in_flight || !encoder.pending || !encoder.has_newest_frame) {
            session.starved_since_us = 0;
            return S_OK;
        }
        device = encoder.device;
        width = encoder.newest_width;
        height = encoder.newest_height;
        config = encoder.config;
    }
    const uint32_t picture_width = (config.output_width ? config.output_width : width) & ~1u;
    const uint32_t picture_height = (config.output_height ? config.output_height : height) & ~1u;
    const bool is_resized = session.in_width != (width & ~1u) || session.in_height != (height & ~1u) ||
                            session.width != picture_width || session.height != picture_height;
    bool drc_resized = false;
    if (session.is_open() && session.is_nvenc && session.nvenc && session.device == device &&
        session.codec_id == config.codec && is_resized && !settings_need_session(encoder, config) &&
        session.nvenc->can_reconfigure_resolution(picture_width, picture_height)) {
        // Dynamic Resolution Change (DRC): resize the NV12/BGRA surfaces and reconfigure NVENC in
        // place without tearing down the encoding session on ABR resolution steps.
        session.nvenc->unregister_surfaces();
        session.video_device.Reset();
        session.video_context.Reset();
        session.enumerator.Reset();
        session.processor.Reset();
        for (auto& s : session.surfaces) s.Reset();
        for (auto& o : session.outputs) o.Reset();
        for (auto& v : session.ring_inputs) v.Reset();
        session.readback.Reset();
        session.in_width = width & ~1u;
        session.in_height = height & ~1u;
        session.width = picture_width;
        session.height = picture_height;
        session.next_surface = 0;
        if (SUCCEEDED(create_processor(session, width, height))) {
            ID3D11Texture2D* raw_surfaces[kNv12Surfaces]{};
            for (uint32_t i = 0; i < kNv12Surfaces; ++i) raw_surfaces[i] = session.surfaces[i].Get();
            const uint32_t frame_rate = rdx_capture_level_fps(session.width, session.height, config.expected_fps);
            const uint32_t mean_bitrate = transform_bitrate(config.bitrate_bps);
            if (session.nvenc->reconfigure_resolution(session.width, session.height, raw_surfaces, kNv12Surfaces,
                                                      mean_bitrate, frame_rate, config.max_qp)) {
                session.bitrate = session.nvenc->bitrate();
                session.expected_fps = session.nvenc->frame_rate();
                session.max_qp = session.nvenc->max_qp();
                session.header = session.nvenc->header();
                session.is_rate_waiting = false;
                session.rpi_recovery_pending = false;
                std::lock_guard<std::mutex> guard(encoder.lock);
                uint32_t caps = rdx_win_enc::kCapNvenc;
                if (session.nvenc->gdr_enabled()) caps |= rdx_win_enc::kCapGdr;
                if (session.nvenc->rpi_enabled()) caps |= rdx_win_enc::kCapRpi;
                encoder.session_caps = caps;
                encoder.level_interval_us = level_interval_us(session.width, session.height);
                encoder.force_key = true;
                encoder.rpi_recovery_due = false;
                if (encoder.config.bitrate_bps == config.bitrate_bps &&
                    encoder.config.expected_fps == config.expected_fps &&
                    encoder.config.max_qp == config.max_qp) {
                    encoder.rate_dirty = false;
                }
                mirror_rate(encoder);
                drc_resized = true;
            }
        }
    }
    if (!drc_resized && (!session.is_open() || session.device != device || is_resized ||
        session.codec_id != config.codec || settings_need_session(encoder, config))) {
        close_session(encoder);
        const HRESULT opened = open_session(encoder, device, width, height, config);
        if (FAILED(opened)) return opened;
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.session_open = true;
        encoder.session_is_nvenc = session.is_nvenc;
        uint32_t caps = 0;
        if (session.is_nvenc && session.nvenc) {
            caps |= rdx_win_enc::kCapNvenc;
            if (session.nvenc->gdr_enabled()) caps |= rdx_win_enc::kCapGdr;
            if (session.nvenc->rpi_enabled()) caps |= rdx_win_enc::kCapRpi;
        } else if (session.mft_ltr_enabled) {
            caps |= rdx_win_enc::kCapRpi;
        }
        encoder.session_caps = caps;
        encoder.level_interval_us = level_interval_us(session.width, session.height);
        encoder.force_key = true;
        // The new session codes at the bitrate it was opened with; one set since is still to apply.
        if (encoder.config.bitrate_bps == config.bitrate_bps &&
            (!session.is_nvenc ||
             (encoder.config.expected_fps == config.expected_fps && encoder.config.max_qp == config.max_qp))) {
            encoder.rate_dirty = false;
        }
        mirror_rate(encoder);
        ++encoder.stats.sessions;
    }
    bool starve_injected = false;
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.cap_holding = cap_wait(encoder, host_time_us()) > 0;
        if (encoder.cap_holding) {
            session.starved_since_us = 0;
            return S_OK;
        }
        starve_injected = encoder.starve_injected;
    }
    if (!session.need_input || starve_injected) {
        if (!session.starved_since_us) session.starved_since_us = host_time_us();
        // The pending frame now waits for the transform (a new one warming up included), not
        // for the gate: a capture that replaces it says the encoder is behind again.
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.gate_holding = false;
        return S_OK;
    }
    session.starved_since_us = 0;
    if (!encoder.admission(encoder.context)) {
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.gate_holding = encoder.pending;
        ++encoder.stats.gate_closed;
        return S_OK;
    }
    const uint32_t index = session.next_surface;
    bool key = false;
    bool rpi_recovery = false;
    int64_t capture_us = 0;
    int64_t started_us = 0;
    int64_t cap_next_before = 0, last_start_before = 0;
    bool refresh = false;
    // What a refresh that does not start is checked against: a capture submitted or a stop meanwhile
    // replaces it (two pictures can carry the same capture stamp, so the stamp cannot tell).
    uint64_t submitted_before = 0, epoch_before = 0;
    std::vector<RECT> dirty_rects;
    {
        std::unique_lock<std::mutex> guard(encoder.lock);
        if (!encoder.running || !encoder.pending || encoder.newest_width != width ||
            encoder.newest_height != height || encoder.device != device) return S_OK;
        capture_us = encoder.newest_capture_us;
        refresh = encoder.pending_refresh;
        submitted_before = encoder.stats.submitted;
        epoch_before = encoder.epoch;
        const uint64_t read_generation = encoder.newest_generation;
        const HRESULT queued = queue_picture(encoder, guard, index, dirty_rects);
        if (FAILED(queued)) return queued;
        if (!encoder.running || encoder.epoch != epoch_before) {
            const bool need_wake = encoder.running && encoder.pending;
            guard.unlock();
            if (need_wake) SetEvent(encoder.box->wake);
            return S_OK;
        }
        const bool newer_arrived =
            encoder.stats.submitted != submitted_before || encoder.newest_generation != read_generation;
        if (!newer_arrived) {
            encoder.pending = false;
            encoder.pending_refresh = false;
        }
        encoder.cap_holding = false;
        encoder.gate_holding = false;
        key = encoder.force_key;
        encoder.force_key = false;
        rpi_recovery = !key && session.rpi_recovery_pending;
        session.rpi_recovery_pending = false;
        encoder.rpi_recovery_due = false;
        encoder.in_flight = true;
        encoder.in_flight_recovery = rpi_recovery;
        encoder.in_flight_epoch = encoder.epoch;
        encoder.in_flight_since = host_time_us();
        started_us = encoder.in_flight_since;
        cap_next_before = encoder.cap_next_us;
        last_start_before = encoder.last_start_us;
        // A forced key frame is never held but spends the interval like a capture (docs/direct.md §8.3).
        if (!refresh || key) cap_started(encoder, encoder.in_flight_since);
        encoder.in_flight_capture_us = capture_us;
        encoder.in_flight_width = session.width;
        encoder.in_flight_height = session.height;
    }
    session.next_surface = (index + 1) % kNv12Surfaces;
    if (session.is_nvenc) {
        const RECT* rects = refresh ? nullptr : dirty_rects.data();
        const uint32_t rect_count = refresh ? 0u : static_cast<uint32_t>(dirty_rects.size());
        struct NvencDeliver {
            static void call(void* ctx, const uint8_t* bytes, size_t length, bool is_key) {
                deliver_frame(*static_cast<Encoder*>(ctx), bytes, length, is_key, host_time_us());
            }
        };
        if (!session.nvenc->encode(index, capture_us, key, &NvencDeliver::call, &encoder, rects, rect_count)) {
            return E_FAIL;
        }
        return S_OK;
    }
    const bool saved_ltr = session.mft_ltr_enabled;
    Session::MftLtrState ltr_before;
    if (saved_ltr) ltr_before = session.mft_ltr;
    bool mft_used_ltr = false;
    if (key) {
        set_codec(session.codec.Get(), CODECAPI_AVEncVideoForceKeyFrame, 1);
        session.mft_ltr = {};
    } else if (session.mft_ltr_enabled && session.mft_ltr.pending_use_ltr_mask != 0) {
        const uint32_t use_ltr = kMftUseLtrConstraint | (session.mft_ltr.pending_use_ltr_mask & 0xffffu);
        if (SUCCEEDED(set_codec(session.codec.Get(), CODECAPI_AVEncVideoUseLTRFrame, use_ltr))) {
            session.mft_ltr.pending_use_ltr_mask = 0;
            mft_used_ltr = true;
        } else {
            // MFT refused UseLTRFrame: do not clear pending_use_ltr_mask or emit a false
            // kOutputFlagRecovery. Fall back to forcing an IDR key frame so recovery still completes.
            rpi_recovery = false;
            {
                std::lock_guard<std::mutex> guard(encoder.lock);
                encoder.in_flight_recovery = false;
            }
            if (SUCCEEDED(set_codec(session.codec.Get(), CODECAPI_AVEncVideoForceKeyFrame, 1))) {
                key = true;
                session.mft_ltr = {};
            } else {
                std::lock_guard<std::mutex> guard(encoder.lock);
                encoder.force_key = true;
            }
        }
    }
    if (!key && rpi_recovery && !mft_used_ltr) {
        rpi_recovery = false;
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.in_flight_recovery = false;
    }
    int64_t mft_track_us = capture_us;
    bool mft_aliased = false;
    if (session.mft_ltr_enabled) {
        if (key || !session.mft_ltr.has_max_capture_us) {
            session.mft_ltr.has_max_capture_us = true;
            session.mft_ltr.max_capture_us = capture_us;
        } else if (capture_us <= session.mft_ltr.max_capture_us) {
            for (auto& slot : session.mft_ltr.slots) {
                if (slot.valid && slot.capture_us >= capture_us) slot.aliased = true;
            }
            for (auto& entry : session.mft_ltr.recent) {
                if (entry.valid && entry.capture_us >= capture_us) entry.aliased = true;
            }
            mft_track_us = session.mft_ltr.max_capture_us;
            mft_aliased = true;
        } else {
            session.mft_ltr.max_capture_us = capture_us;
        }
    }
    if (session.mft_ltr_enabled && (key || session.mft_ltr.frames_since_ltr >= kMftLtrRefreshInterval)) {
        const uint32_t ltr_slot = session.mft_ltr.next_slot;
        if (SUCCEEDED(set_codec(session.codec.Get(), CODECAPI_AVEncVideoMarkLTRFrame, ltr_slot))) {
            session.mft_ltr.slots[ltr_slot] = {mft_track_us, true, mft_aliased};
            session.mft_ltr.next_slot = (ltr_slot + 1) % kMftLtrSlots;
            session.mft_ltr.frames_since_ltr = 0;
        }
    }
    if (session.mft_ltr_enabled) {
        session.mft_ltr.recent[session.mft_ltr.recent_head] = {mft_track_us, true, false, mft_aliased};
        session.mft_ltr.recent_head = (session.mft_ltr.recent_head + 1) % kMftRefRingSize;
        ++session.mft_ltr.frames_since_ltr;
    }
    ComPtr<IMFMediaBuffer> buffer;
    ComPtr<IMFSample> sample;
    HRESULT result = input_buffer(session, index, buffer);
    if (SUCCEEDED(result)) result = rdx_mf::CreateSample(&sample);
    if (SUCCEEDED(result)) result = sample->AddBuffer(buffer.Get());
    // The software transform is given when each encode started, which only increases: it appears to
    // share its bits out by the samples' times (frames of test captures stamped 1 us apart shrank
    // when the bitrate rose tenfold), and a refresh repeats the stamp of the capture it re-encodes.
    // The hardware transforms keep the capture's time.
    const int64_t sample_us = session.is_software ? started_us : capture_us;
    if (SUCCEEDED(result)) result = sample->SetSampleTime(sample_us * 10);
    const uint32_t frame_rate = rdx_capture_level_fps(session.width, session.height, config.expected_fps);
    if (SUCCEEDED(result)) result = sample->SetSampleDuration(10'000'000 / std::max(frame_rate, 1u));
    if (SUCCEEDED(result)) result = session.transform->ProcessInput(session.input_stream, sample.Get(), 0);
    if (result == MF_E_NOTACCEPTING) {
        const bool will_drain = session.is_software && may_drain;
        session.need_input = 0;
        if (saved_ltr) {
            session.mft_ltr = ltr_before;
        }
        if (!will_drain && rpi_recovery) {
            session.rpi_recovery_pending = true;
        }
        {
            std::lock_guard<std::mutex> guard(encoder.lock);
            encoder.in_flight = false;
            encoder.in_flight_recovery = false;
            encoder.pending = true;
            encoder.force_key = encoder.force_key || key || will_drain;
            if (!will_drain && rpi_recovery) encoder.rpi_recovery_due = true;
            // Nothing started, so the cap does not count it; a refresh that did not start still waits as
            // one, unless a capture or a stop replaced it meanwhile.
            encoder.cap_next_us = cap_next_before;
            encoder.last_start_us = last_start_before;
            encoder.pending_refresh =
                refresh && encoder.stats.submitted == submitted_before && encoder.epoch == epoch_before;
        }
        if (!will_drain) return S_OK;
        const HRESULT drained = drain_software(encoder);
        return FAILED(drained) ? drained : try_encode(encoder, false);
    }
    if (SUCCEEDED(result)) {
        --session.need_input;
        ++session.owed_outputs;
    }
    if (SUCCEEDED(result) && session.is_software) result = pull_output(encoder);
    return result;
}

// Until the watchdog of a frame in flight, the end of the cap's hold, or the starvation bound of a
// frame waiting for the transform to ask for input, whichever comes first.
DWORD wait_ms(Encoder& encoder) {
    int64_t deadline = INT64_MAX;
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        if (encoder.in_flight) {
            deadline = encoder.in_flight_since + kStallUs;
        } else if (encoder.pending && encoder.cap_holding) {
            deadline = cap_due(encoder) + std::min(cap_interval(encoder) / 4, kCapLateUs);
        }
    }
    if (encoder.session.starved_since_us) {
        deadline = std::min(deadline, encoder.session.starved_since_us + kStallUs);
    }
    if (deadline == INT64_MAX) return INFINITE;
    const int64_t left = deadline - host_time_us();
    return left <= 0 ? 0 : static_cast<DWORD>(left / 1000 + 1);
}

// Returns a failure status to report, or 0.
int32_t handle_events(Encoder& encoder) {
    std::deque<Event> events;
    {
        std::lock_guard<std::mutex> guard(encoder.box->lock);
        events.swap(encoder.box->events);
    }
    for (const Event& event : events) {
        if (!encoder.session.transform || encoder.session.is_nvenc || event.generation != encoder.session.generation) {
            continue;
        }
        if (FAILED(event.status) || event.type == MEError) return FAILED(event.status) ? event.status : E_FAIL;
        if (event.type == METransformNeedInput) {
            ++encoder.session.need_input;
        } else if (event.type == METransformHaveOutput) {
            const HRESULT result = take_output(encoder);
            if (FAILED(result)) return result;
        }
    }
    return 0;
}

bool stalled(Encoder& encoder) {
    std::lock_guard<std::mutex> guard(encoder.lock);
    return encoder.in_flight && host_time_us() - encoder.in_flight_since >= kStallUs;
}

// A frame has waited kStallUs for a session that asks for no input (probe P1 once waited more than
// 3 s for a fresh session's first key frame). The session is replaced once, and the new one starts
// with a key frame; a replacement that starves before anything comes out is a stall. Returns a
// failure status to report, or 0.
int32_t handle_starvation(Encoder& encoder) {
    const int64_t since = encoder.session.starved_since_us;
    if (!since || host_time_us() - since < kStallUs) return 0;
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        // A session that has just asked for input is not starved, unless a fault says it is.
        if (encoder.session.need_input > 0 && !encoder.starve_injected) return 0;
        ++encoder.stats.starved;
        // The injected fault starves the session it was injected into, not its replacement.
        encoder.starve_injected = false;
    }
    if (encoder.replaced_starved) return kStatusStalled;
    encoder.replaced_starved = true;
    close_session(encoder);
    return 0;
}

uint32_t mft_invalidate_after(Session& session, int64_t acked_capture_us) {
    if (!session.mft_ltr_enabled) return 0;
    auto is_unacked = [acked_capture_us](int64_t ts, bool aliased) {
        return ts > acked_capture_us || (ts == acked_capture_us && aliased);
    };
    int best_slot = -1;
    int64_t best_us = INT64_MIN;
    for (uint32_t s = 0; s < kMftLtrSlots; ++s) {
        if (!session.mft_ltr.slots[s].valid) continue;
        if (is_unacked(session.mft_ltr.slots[s].capture_us, session.mft_ltr.slots[s].aliased)) {
            // Lost/unacked or aliased LTR frame must never be referenced later once acked_capture_us advances.
            session.mft_ltr.slots[s].valid = false;
        } else if (session.mft_ltr.slots[s].capture_us > best_us) {
            best_us = session.mft_ltr.slots[s].capture_us;
            best_slot = static_cast<int>(s);
        }
    }
    if (best_slot < 0) {
        session.mft_ltr.pending_use_ltr_mask = 0;
        session.rpi_recovery_pending = false;
        return 0;
    }
    uint32_t invalidated = 0;
    for (auto& entry : session.mft_ltr.recent) {
        if (!entry.valid || entry.invalidated || !is_unacked(entry.capture_us, entry.aliased)) continue;
        entry.invalidated = true;
        ++invalidated;
    }
    if (invalidated > 0) {
        session.mft_ltr.pending_use_ltr_mask = (1u << static_cast<uint32_t>(best_slot));
    }
    return invalidated;
}

void handle_invalidate(Encoder& encoder) {
    int64_t acked_us = 0;
    uint64_t seq = 0;
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        if (!encoder.invalidate_pending) return;
        encoder.invalidate_pending = false;
        acked_us = encoder.invalidate_acked_us;
        seq = encoder.invalidate_seq;
    }
    uint32_t invalidated = 0;
    if (encoder.session.is_nvenc && encoder.session.nvenc) {
        if (!encoder.session.nvenc->invalidate_after(acked_us, &invalidated)) {
            invalidated = 0;
        }
    } else if (encoder.session.mft_ltr_enabled) {
        invalidated = mft_invalidate_after(encoder.session, acked_us);
    }
    if (invalidated > 0) {
        encoder.session.rpi_recovery_pending = true;
    }
    {
        std::lock_guard<std::mutex> guard(encoder.lock);
        encoder.invalidate_last_count = invalidated;
        encoder.invalidate_done_seq = std::max(encoder.invalidate_done_seq, seq);
        if (invalidated > 0 && encoder.running) {
            // Wake / trigger an immediate RPI recovery P-frame even on idle screens where no new
            // Desktop Duplication capture is arriving.
            encoder.rpi_recovery_due = true;
            if (encoder.has_newest_frame && !encoder.pending) {
                encoder.pending = true;
                encoder.pending_refresh = true;
            }
        }
        encoder.settled.notify_all();
    }
}

void run(Encoder& encoder) {
    ComScope com;
    for (;;) {
        WaitForSingleObject(encoder.box->wake, wait_ms(encoder));
        int32_t status = handle_events(encoder);
        bool quit = false;
        bool stop = false;
        {
            std::lock_guard<std::mutex> guard(encoder.lock);
            quit = encoder.quit;
            stop = !encoder.running && !encoder.in_flight && encoder.session_open;
        }
        if (quit) break;
        if (!status && stalled(encoder)) status = kStatusStalled;
        if (!status) status = handle_starvation(encoder);
        if (status) {
            fail(encoder, status);
            continue;
        }
        if (stop) {
            encoder.replaced_starved = false;
            close_session(encoder);
            continue;
        }
        handle_invalidate(encoder);
        const HRESULT result = try_encode(encoder);
        if (FAILED(result)) fail(encoder, result);
    }
    close_session(encoder);
}

void wake(Encoder& encoder) { SetEvent(encoder.box->wake); }

bool valid_output_size(uint32_t width, uint32_t height) {
    if (!width && !height) return true;
    return width >= 2 && height >= 2 && width <= 8192 && height <= 8192;
}

bool valid_config(const Config& config) {
    return config.bitrate_bps >= kMinBitrate && config.bitrate_bps <= kMaxBitrate && config.expected_fps >= 1 &&
           config.expected_fps <= kMaxCapFps && config.max_qp <= 51 &&
           valid_output_size(config.output_width, config.output_height);
}

void ensure_multithread(ID3D11Device* device) {
    ComPtr<ID3D11Multithread> multithread;
    if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(&multithread)))) {
        multithread->SetMultithreadProtected(TRUE);
    }
}

// The session the codec probe opens: a common size and rate, which the transform must take.
constexpr uint32_t kProbeWidth = 1920;
constexpr uint32_t kProbeHeight = 1080;
constexpr uint32_t kProbeBitrateBps = 20'000'000;
constexpr uint32_t kProbeFps = 60;
// The QP cap a host starts its sessions with (docs/direct.md §17), which a software session must
// take too.
constexpr uint32_t kProbeMaxQp = 36;

// Whether a transform of `codec` on `adapter` opens a session the way open_session opens one (the
// asynchronous transform on a device manager of a capture-like device, low-latency mode, the
// profile and BT.709 tags of the output type, NV12 input), short of streaming, and shuts it down
// again. A failure is logged with its step's result.
bool session_opens(IDXGIAdapter1* adapter, uint32_t codec, bool* dynamic_bitrate_out = nullptr) {
    Session session;
    session.codec_id = codec;
    D3D_FEATURE_LEVEL level{};
    HRESULT result = D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                       D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                       nullptr, 0, D3D11_SDK_VERSION, &session.device, &level, &session.context);
    if (SUCCEEDED(result)) {
        ensure_multithread(session.device.Get());
        session.width = session.in_width = kProbeWidth;
        session.height = session.in_height = kProbeHeight;
        UINT token = 0;
        result = rdx_mf::CreateDXGIDeviceManager(&token, &session.manager);
        if (SUCCEEDED(result)) result = session.manager->ResetDevice(session.device.Get(), token);
    }
    const Config config{kProbeBitrateBps, kProbeFps, 0, kFlagCbr, 0, 0, codec};
    if (SUCCEEDED(result)) result = configure_transform(session, std::make_shared<Mailbox>(), config);
    if (SUCCEEDED(result) && dynamic_bitrate_out) {
        *dynamic_bitrate_out =
            session.codec && session.codec->IsModifiable(&CODECAPI_AVEncCommonMeanBitRate) == S_OK;
    }
    shut_down_transform(session);
    if (FAILED(result)) {
        std::fprintf(stderr,
                     "direct media: no encoder session of codec %u opened on the primary adapter (0x%08lx); "
                     "it is not offered\n",
                     codec, static_cast<unsigned long>(result));
        std::fflush(stderr);
    }
    return SUCCEEDED(result);
}

// Whether the video processor of the adapter that drives the primary display converts the way a
// software session needs: a BGRA desktop texture to NV12 surfaces at the probe size, and their
// staging read-back (create_processor), on a device made as the capture makes one. The software
// transform is fed nothing else, so where this fails a host answers no Direct session rather
// than failing every attempt. A failure is logged with its step's result.
bool software_conversion_opens() {
    const ComPtr<IDXGIAdapter1> adapter = primary_adapter();
    if (!adapter) {
        std::fprintf(stderr, "direct media: no adapter drives the primary display; the software H.264 encoder "
                             "is not offered\n");
        std::fflush(stderr);
        return false;
    }
    Session session;
    session.is_software = true;
    session.width = session.in_width = kProbeWidth;
    session.height = session.in_height = kProbeHeight;
    D3D_FEATURE_LEVEL level{};
    HRESULT result = D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                       D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                       nullptr, 0, D3D11_SDK_VERSION, &session.device, &level, &session.context);
    if (SUCCEEDED(result)) result = create_processor(session, kProbeWidth, kProbeHeight);
    UINT support = 0;
    if (SUCCEEDED(result)) result = session.enumerator->CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM, &support);
    if (SUCCEEDED(result) && !(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT)) result = E_NOTIMPL;
    if (FAILED(result)) {
        std::fprintf(stderr,
                     "direct media: the primary adapter's video processor does not convert for the software "
                     "H.264 encoder (0x%08lx); it is not offered\n",
                     static_cast<unsigned long>(result));
        std::fflush(stderr);
    }
    return SUCCEEDED(result);
}

// Whether Microsoft's software H.264 transform opens a session the way open_session opens a
// software one (low-latency mode, CBR, the QP cap a host starts with, the High profile output type
// with the BT.709 tags, NV12 input), short of streaming. The transform needs no device; the
// conversion that feeds it is probed apart (software_conversion_opens). A failure is logged with
// its step's result.
bool software_opens() {
    Session session;
    session.codec_id = kCodecH264;
    session.is_software = true;
    session.width = session.in_width = kProbeWidth;
    session.height = session.in_height = kProbeHeight;
    const Config config{kProbeBitrateBps, kProbeFps, kProbeMaxQp, kFlagCbr | kFlagSoftware, 0, 0, kCodecH264};
    const HRESULT result = configure_transform(session, std::make_shared<Mailbox>(), config);
    shut_down_transform(session);
    if (FAILED(result)) {
        std::fprintf(stderr,
                     "direct media: no session of the software H.264 encoder opened (0x%08lx); it is not offered\n",
                     static_cast<unsigned long>(result));
        std::fflush(stderr);
    }
    return SUCCEEDED(result);
}
}

extern "C" int64_t rdx_win_host_time_us() { return host_time_us(); }

// Converts a QueryPerformanceCounter reading (such as a duplication frame's LastPresentTime)
// to host-clock microseconds.
extern "C" int64_t rdx_win_qpc_to_us(int64_t ticks) {
    static const int64_t frequency = [] {
        LARGE_INTEGER value{};
        QueryPerformanceFrequency(&value);
        return value.QuadPart;
    }();
    return ticks / frequency * 1'000'000 + ticks % frequency * 1'000'000 / frequency;
}

namespace {
uint32_t nvenc_codecs_probed() {
    static const uint32_t probed = [] {
        ComScope com;
        if (!rdx_nvenc::available()) return 0u;
        const ComPtr<IDXGIAdapter1> adapter = primary_adapter();
        return rdx_nvenc::probe_codecs(adapter.Get());
    }();
    return probed;
}

struct MftProbeResult {
    uint32_t codecs = 0;
    uint32_t dynamic_bitrate_codecs = 0;
};

const MftProbeResult& mft_probe_info() {
    static const MftProbeResult probed = [] {
        MftProbeResult out{};
        ComScope com;
        MfScope mf;
        if (FAILED(mf.result)) return out;
        const ComPtr<IDXGIAdapter1> adapter = primary_adapter();
        const uint32_t vendor = adapter_vendor(adapter.Get());
        if (!vendor) return out;
        if (!hardware_encoders(vendor, kCodecH264).empty()) {
            out.codecs |= codec_bit(kCodecH264);
            out.dynamic_bitrate_codecs |= codec_bit(kCodecH264);
        }
        for (const uint32_t codec : {kCodecHevc, kCodecAv1}) {
            bool dyn = false;
            if (!hardware_encoders(vendor, codec).empty() && session_opens(adapter.Get(), codec, &dyn)) {
                out.codecs |= codec_bit(codec);
                if (dyn) out.dynamic_bitrate_codecs |= codec_bit(codec);
            }
        }
        return out;
    }();
    return probed;
}

uint32_t mft_codecs_probed() { return mft_probe_info().codecs; }

bool create_encode_device_for(ID3D11Device* source_device, ComPtr<ID3D11Device>& out_device,
                              ComPtr<ID3D11DeviceContext>& out_context) {
    ComPtr<IDXGIDevice> dxgi;
    ComPtr<IDXGIAdapter> src_adapter;
    DXGI_ADAPTER_DESC src_desc{};
    if (!source_device || FAILED(source_device->QueryInterface(IID_PPV_ARGS(&dxgi))) ||
        FAILED(dxgi->GetAdapter(&src_adapter)) || FAILED(src_adapter->GetDesc(&src_desc))) {
        return false;
    }
    ComPtr<IDXGIFactory1> factory;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return false;
    ComPtr<IDXGIAdapter1> matched;
    for (UINT ai = 0; ai < 32; ++ai) {
        ComPtr<IDXGIAdapter1> candidate;
        if (factory->EnumAdapters1(ai, &candidate) != S_OK) break;
        DXGI_ADAPTER_DESC1 desc{};
        if (SUCCEEDED(candidate->GetDesc1(&desc)) &&
            desc.AdapterLuid.LowPart == src_desc.AdapterLuid.LowPart &&
            desc.AdapterLuid.HighPart == src_desc.AdapterLuid.HighPart) {
            matched = std::move(candidate);
            break;
        }
    }
    if (!matched) return false;
    D3D_FEATURE_LEVEL level{};
    ComPtr<ID3D11Device> dev;
    ComPtr<ID3D11DeviceContext> ctx;
    if (FAILED(D3D11CreateDevice(matched.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                 D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                 nullptr, 0, D3D11_SDK_VERSION, &dev, &level, &ctx))) {
        return false;
    }
    ensure_multithread(dev.Get());
    out_device = std::move(dev);
    out_context = std::move(ctx);
    return true;
}

// Under encoder.lock: creates the 2-slot ping-pong shared DXGI texture ring on `source_device`
// and, when decoupled, opens both slots on `encoder.device` via NT shared handles + keyed mutex.
// Falls back cleanly to same-device 2-slot ring on any failure.
bool create_newest_surfaces(Encoder& encoder, uint32_t width, uint32_t height) {
    reset_ring(encoder);

    if (encoder.is_decoupled.load(std::memory_order_relaxed) && encoder.device && encoder.device != encoder.source_device) {
        D3D11_TEXTURE2D_DESC shared_desc{};
        shared_desc.Width = width;
        shared_desc.Height = height;
        shared_desc.MipLevels = 1;
        shared_desc.ArraySize = 1;
        shared_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        shared_desc.SampleDesc.Count = 1;
        shared_desc.Usage = D3D11_USAGE_DEFAULT;
        shared_desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        shared_desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;

        ComPtr<ID3D11Device1> enc_dev1;
        HRESULT hr = encoder.device.As(&enc_dev1);
        Encoder::SharedSlot created[kSharedRingSlots]{};
        for (uint32_t i = 0; i < kSharedRingSlots && SUCCEEDED(hr); ++i) {
            ComPtr<ID3D11Texture2D> src_tex;
            ComPtr<IDXGIResource1> dxgi_res;
            ComPtr<ID3D11Texture2D> enc_tex;
            ComPtr<IDXGIKeyedMutex> src_mtx;
            ComPtr<IDXGIKeyedMutex> enc_mtx;
            HANDLE shared_handle = nullptr;

            hr = encoder.source_device->CreateTexture2D(&shared_desc, nullptr, &src_tex);
            if (SUCCEEDED(hr)) hr = src_tex.As(&dxgi_res);
            if (SUCCEEDED(hr)) {
                hr = dxgi_res->CreateSharedHandle(nullptr, DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE,
                                                  nullptr, &shared_handle);
            }
            if (SUCCEEDED(hr)) hr = enc_dev1->OpenSharedResource1(shared_handle, IID_PPV_ARGS(&enc_tex));
            if (shared_handle) CloseHandle(shared_handle);
            if (SUCCEEDED(hr)) hr = src_tex.As(&src_mtx);
            if (SUCCEEDED(hr)) hr = enc_tex.As(&enc_mtx);
            if (SUCCEEDED(hr)) {
                created[i].src_texture = std::move(src_tex);
                created[i].src_mutex = std::move(src_mtx);
                created[i].enc_texture = std::move(enc_tex);
                created[i].enc_mutex = std::move(enc_mtx);
            }
        }
        if (SUCCEEDED(hr)) {
            for (uint32_t i = 0; i < kSharedRingSlots; ++i) {
                encoder.ring[i] = std::move(created[i]);
            }
            encoder.newest_width = width;
            encoder.newest_height = height;
            ++encoder.newest_generation;
            return true;
        }
        // OpenSharedResource1 / keyed-mutex unavailable: fall back cleanly to same-device path.
        encoder.is_decoupled.store(false, std::memory_order_release);
        encoder.device = encoder.source_device;
        encoder.device_context = encoder.source_context;
        ensure_multithread(encoder.source_device.Get());
    }

    D3D11_TEXTURE2D_DESC owned{};
    owned.Width = width;
    owned.Height = height;
    owned.MipLevels = 1;
    owned.ArraySize = 1;
    owned.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    owned.SampleDesc.Count = 1;
    owned.Usage = D3D11_USAGE_DEFAULT;
    owned.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    for (uint32_t i = 0; i < kSharedRingSlots; ++i) {
        if (FAILED(encoder.source_device->CreateTexture2D(&owned, nullptr, &encoder.ring[i].src_texture))) {
            reset_ring(encoder);
            return false;
        }
        encoder.ring[i].enc_texture = encoder.ring[i].src_texture;
    }
    encoder.newest_width = width;
    encoder.newest_height = height;
    ++encoder.newest_generation;
    return true;
}

// Under encoder.lock: ensures the ping-pong ring matches `source_device` and `(width, height)`.
bool ensure_ring_for(Encoder& encoder, ID3D11Device* source_device, uint32_t width, uint32_t height) {
    if (encoder.source_device.Get() != source_device) {
        reset_ring(encoder);
        encoder.source_device = source_device;
        encoder.source_context.Reset();
        source_device->GetImmediateContext(&encoder.source_context);
        encoder.device.Reset();
        encoder.device_context.Reset();
        if (create_encode_device_for(source_device, encoder.device, encoder.device_context)) {
            encoder.is_decoupled.store(true, std::memory_order_release);
        } else {
            encoder.is_decoupled.store(false, std::memory_order_release);
            ensure_multithread(source_device);
            encoder.device = source_device;
            encoder.device_context = encoder.source_context;
        }
    }
    if (!encoder.ring[0].src_texture || encoder.newest_width != width || encoder.newest_height != height) {
        return create_newest_surfaces(encoder, width, height);
    }
    return true;
}
}  // namespace

// The codecs the adapter that drives the primary display has a hardware encoder for, as bits
// 1 << (codec - 1): bit 0 H.264, bit 1 HEVC, bit 2 AV1, bit 4 HEVC 4:4:4 (NVENC only).
// On NVIDIA with nvEncodeAPI64.dll >= 12.0 (unless forced to MFT), probes NVENC directly;
// otherwise probes Media Foundation hardware transforms.
extern "C" uint32_t rdx_win_encoder_codecs() {
    uint32_t probed = 0;
    if (!g_force_mft.load()) {
        probed = nvenc_codecs_probed();
    }
    if (!probed) {
        probed = mft_codecs_probed();
    }
    return probed & ~g_refused_codecs.load();
}

// 1 when Direct NVENC is available and active on the primary adapter (not forced to MFT).
extern "C" int32_t rdx_win_encoder_nvenc_available() {
    return (!g_force_mft.load() && (nvenc_codecs_probed() & codec_bit(kCodecH264)) != 0) ? 1 : 0;
}

// 1 when the hardware encoder for `codec` supports live mid-stream bitrate updates without forced
// IDR session restarts (always true on NVENC, probed via ICodecAPI::IsModifiable on MFT).
extern "C" int32_t rdx_win_encoder_codec_dynamic_bitrate(uint32_t codec) {
    if (!known_codec(codec)) return 0;
    const uint32_t bit = codec_bit(codec);
    if (!g_force_mft.load() && (nvenc_codecs_probed() & bit) != 0) return 1;
    return (mft_probe_info().dynamic_bitrate_codecs & bit) != 0 ? 1 : 0;
}

// 1 when this encoder uses Direct NVENC (either in its open session, or configured to open one).
extern "C" int32_t rdx_win_encoder_is_nvenc(const RdxWinEncoder* raw) {
    if (!raw) return 0;
    const auto* encoder = reinterpret_cast<const Encoder*>(raw);
    std::lock_guard<std::mutex> guard(encoder->lock);
    if (encoder->session_open) return encoder->session_is_nvenc ? 1 : 0;
    if ((encoder->config.flags & (kFlagSoftware | kFlagForceMft)) != 0 || g_force_mft.load() ||
        encoder->nvenc_fallback_mft) {
        return 0;
    }
    return (nvenc_codecs_probed() & codec_bit(kCodecH264)) != 0 ? 1 : 0;
}

// 1 when this encoder's D3D11 device is decoupled from the capture device via shared texture.
extern "C" int32_t rdx_win_encoder_is_decoupled(const RdxWinEncoder* raw) {
    if (!raw) return 0;
    const auto* encoder = reinterpret_cast<const Encoder*>(raw);
    return encoder->is_decoupled.load(std::memory_order_acquire) ? 1 : 0;
}

// Development override (RDX_DIRECT_MEDIA_ENCODER=mft): force Media Foundation transforms instead of NVENC.
extern "C" void rdx_win_encoder_set_force_mft(int32_t force_mft) {
    g_force_mft.store(force_mft != 0);
}

// Invalidates reference frames captured after `acked_capture_us` on an active NVENC RPI session.
// Returns the number of invalidated reference frames, or 0 if MFT/software/unsupported/nothing matched.
extern "C" uint32_t rdx_win_enc_invalidate_after(rdx_win_enc_t* raw, int64_t acked_capture_us) {
    if (!raw) return 0;
    auto* encoder = reinterpret_cast<Encoder*>(raw);
    if (std::this_thread::get_id() == encoder->worker.get_id()) {
        uint32_t invalidated = 0;
        if (encoder->session.is_nvenc && encoder->session.nvenc) {
            if (!encoder->session.nvenc->invalidate_after(acked_capture_us, &invalidated)) {
                invalidated = 0;
            }
        } else if (encoder->session.mft_ltr_enabled) {
            invalidated = mft_invalidate_after(encoder->session, acked_capture_us);
        }
        if (invalidated > 0) {
            encoder->session.rpi_recovery_pending = true;
            std::lock_guard<std::mutex> guard(encoder->lock);
            if (encoder->running) {
                encoder->rpi_recovery_due = true;
                if (encoder->has_newest_frame && !encoder->pending) {
                    encoder->pending = true;
                    encoder->pending_refresh = true;
                }
            }
            wake(*encoder);
        }
        return invalidated;
    }
    std::unique_lock<std::mutex> guard(encoder->lock);
    if (encoder->quit || !encoder->session_open || !(encoder->session_caps & rdx_win_enc::kCapRpi)) {
        return 0;
    }
    const uint64_t seq = ++encoder->invalidate_seq;
    encoder->invalidate_acked_us = acked_capture_us;
    encoder->invalidate_pending = true;
    wake(*encoder);
    const bool done = encoder->settled.wait_for(guard, std::chrono::milliseconds(50), [encoder, seq] {
        return encoder->invalidate_done_seq >= seq || encoder->quit || !encoder->session_open;
    });
    return (done && encoder->invalidate_done_seq >= seq) ? encoder->invalidate_last_count : 0;
}

// Writes the active encoder capability bitmask (kCapNvenc | kCapGdr | kCapRpi) to `caps_out`.
extern "C" void rdx_win_enc_capabilities(const rdx_win_enc_t* raw, uint32_t* caps_out) {
    if (!caps_out) return;
    *caps_out = 0;
    if (!raw) return;
    const auto* encoder = reinterpret_cast<const Encoder*>(raw);
    std::lock_guard<std::mutex> guard(encoder->lock);
    if (encoder->session_open) {
        *caps_out = encoder->session_caps;
        return;
    }
    if ((encoder->config.flags & (kFlagSoftware | kFlagForceMft)) == 0 && !g_force_mft.load() &&
        !encoder->nvenc_fallback_mft && (nvenc_codecs_probed() & codec_bit(kCodecH264)) != 0) {
        *caps_out = rdx_win_enc::kCapNvenc;
    }
}

// 1 when the adapter that drives the primary display has a hardware H.264 encoder transform.
extern "C" int32_t rdx_win_encoder_available() {
    return (rdx_win_encoder_codecs() & codec_bit(kCodecH264)) ? 1 : 0;
}

// 1 when the primary adapter's video processor converts for Microsoft's software H.264 transform
// (software_conversion_opens) and the transform opens a session here (software_opens). Probed once
// per process, any thread.
extern "C" int32_t rdx_win_encoder_software_available() {
    static const bool probed = [] {
        ComScope com;
        MfScope mf;
        return SUCCEEDED(mf.result) && software_conversion_opens() && software_opens();
    }();
    return probed ? 1 : 0;
}

// The PCI vendor id of the adapter that drives the primary display, whose hardware transforms
// the encoder opens; 0 when none is found. Read once per process, any thread.
extern "C" uint32_t rdx_win_encoder_vendor() {
    static const uint32_t vendor = [] { return adapter_vendor(primary_adapter().Get()); }();
    return vendor;
}

namespace {
// Whether sessions of `codec` open here on the software transform, or on the hardware ones: the
// software transform codes H.264 alone, and HEVC 4:4:4 requires Direct NVENC (not MFT).
bool codes(bool is_software, bool force_mft, uint32_t codec) {
    if (is_software) return codec == kCodecH264 && rdx_win_encoder_software_available();
    if ((force_mft || g_force_mft.load()) && codec == kCodecHevc444) return false;
    return rdx_win_encoder_available() && (rdx_win_encoder_codecs() & codec_bit(codec));
}
}

extern "C" uint32_t rdx_win_encoder_create(const Config* config, OutputFn output, FailureFn failure,
                                           AdmissionFn admission, void* context, Encoder** out) {
    if (!config || !output || !failure || !admission || !out || !valid_config(*config) || !known_codec(config->codec)) {
        return kInvalid;
    }
    *out = nullptr;
    const bool is_software = (config->flags & kFlagSoftware) != 0;
    const bool force_mft = (config->flags & kFlagForceMft) != 0;
    if (!codes(is_software, force_mft, config->codec)) return kUnavailable;
    std::unique_ptr<Encoder> encoder(new (std::nothrow) Encoder());
    if (!encoder) return kFailed;
    const bool has_nvenc = !is_software && !(config->flags & kFlagForceMft) && rdx_win_encoder_nvenc_available() != 0;
    if (FAILED(encoder->mf.result) && !has_nvenc) return kUnavailable;
    encoder->config = *config;
    encoder->output = output;
    encoder->failure = failure;
    encoder->admission = admission;
    encoder->context = context;
    if (!encoder->box->wake) return kFailed;
    Encoder* raw = encoder.get();
    try {
        encoder->worker = std::thread([raw] { run(*raw); });
    } catch (...) {
        return kFailed;
    }
    *out = encoder.release();
    return kOk;
}

// Acquires a free ping-pong shared DXGI slot on `source_device` so capture can copy (and
// optionally draw the cursor) directly into the encoder's shared texture without an extra
// intermediate VRAM copy or contending with the encoder's active read slot.
extern "C" ID3D11Texture2D* rdx_win_encoder_acquire_write_slot(void* raw_encoder, ID3D11Device* source_device,
                                                               uint32_t width, uint32_t height,
                                                               uint32_t* slot_out) {
    auto* encoder = static_cast<Encoder*>(raw_encoder);
    if (!encoder || !source_device || !slot_out || width < 2 || height < 2 || width > 8192 || height > 8192) {
        return nullptr;
    }
    ComPtr<ID3D11Texture2D> tex;
    ComPtr<IDXGIKeyedMutex> mtx;
    uint32_t slot = 0;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        if (encoder->write_in_use_slot >= 0) return nullptr;
        if (!ensure_ring_for(*encoder, source_device, width, height)) return nullptr;
        if (encoder->encode_in_use_slot >= 0) {
            slot = 1u - (static_cast<uint32_t>(encoder->encode_in_use_slot) % kSharedRingSlots);
        } else if (encoder->has_newest_frame) {
            slot = 1u - (encoder->newest_slot % kSharedRingSlots);
        } else {
            slot = 0;
        }
        tex = encoder->ring[slot].src_texture;
        if (encoder->is_decoupled.load(std::memory_order_relaxed)) mtx = encoder->ring[slot].src_mutex;
        if (!tex) return nullptr;
        encoder->write_in_use_slot = static_cast<int32_t>(slot);
        encoder->active_write_texture = tex;
        encoder->active_write_mutex = mtx;
        encoder->active_write_generation = encoder->newest_generation;
    }
    if (mtx && mtx->AcquireSync(0, 100) != S_OK) {
        std::lock_guard<std::mutex> guard(encoder->lock);
        if (encoder->write_in_use_slot == static_cast<int32_t>(slot)) {
            encoder->write_in_use_slot = -1;
            encoder->active_write_texture.Reset();
            encoder->active_write_mutex.Reset();
            encoder->active_write_generation = 0;
        }
        return nullptr;
    }
    *slot_out = slot;
    return tex.Get();
}

extern "C" uint32_t rdx_win_encoder_commit_write_slot(void* raw_encoder, uint32_t slot, int64_t capture_us,
                                                      const RECT* dirty_rects, uint32_t dirty_count) {
    auto* encoder = static_cast<Encoder*>(raw_encoder);
    if (!encoder || slot >= kSharedRingSlots) return kInvalid;
    ComPtr<IDXGIKeyedMutex> mtx;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        if (encoder->write_in_use_slot != static_cast<int32_t>(slot)) return kInvalid;
        mtx = encoder->active_write_mutex;
    }
    HRESULT release_hr = S_OK;
    if (mtx) release_hr = mtx->ReleaseSync(0);
    bool committed = false;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        if (encoder->write_in_use_slot != static_cast<int32_t>(slot)) return kInvalid;
        const bool same_ring =
            SUCCEEDED(release_hr) &&
            encoder->active_write_generation == encoder->newest_generation &&
            encoder->ring[slot].src_texture.Get() == encoder->active_write_texture.Get() &&
            encoder->ring[slot].enc_texture != nullptr;
        encoder->write_in_use_slot = -1;
        encoder->active_write_texture.Reset();
        encoder->active_write_mutex.Reset();
        encoder->active_write_generation = 0;
        if (same_ring) {
            // A capture the cap or the closed gate held is no sign of a busy encoder, which is what the
            // count tells: it waited for the frame rate or the pace.
            if (encoder->pending && !encoder->cap_holding && !encoder->gate_holding) ++encoder->stats.replaced_pending;
            encoder->newest_slot = slot;
            encoder->has_newest_frame = true;
            encoder->newest_capture_us = capture_us;
            encoder->newest_dirty_rects.clear();
            if (dirty_rects && dirty_count > 0) {
                const size_t n = std::min<size_t>(dirty_count, kMaxDirtyRects);
                encoder->newest_dirty_rects.assign(dirty_rects, dirty_rects + n);
            }
            encoder->pending = encoder->running;
            encoder->pending_refresh = false;
            ++encoder->stats.submitted;
            committed = true;
        }
    }
    if (!committed) return kFailed;
    wake(*encoder);
    return kOk;
}

extern "C" void rdx_win_encoder_abort_write_slot(void* raw_encoder, uint32_t slot) {
    auto* encoder = static_cast<Encoder*>(raw_encoder);
    if (!encoder || slot >= kSharedRingSlots) return;
    ComPtr<IDXGIKeyedMutex> mtx;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        if (encoder->write_in_use_slot != static_cast<int32_t>(slot)) return;
        mtx = std::move(encoder->active_write_mutex);
        encoder->active_write_texture.Reset();
        encoder->active_write_generation = 0;
        encoder->write_in_use_slot = -1;
    }
    if (mtx) mtx->ReleaseSync(0);
}

// Any thread, while `source` (a BGRA texture) is valid: copies it into a free ping-pong slot on
// the source's device, forwarding optional dirty-rect metadata for NVENC ROI.
extern "C" uint32_t rdx_win_encoder_submit_texture_dirty(void* raw_encoder, ID3D11Texture2D* source,
                                                         int64_t capture_us, const RECT* dirty_rects,
                                                         uint32_t dirty_count) {
    auto* encoder = static_cast<Encoder*>(raw_encoder);
    if (!encoder || !source) return kInvalid;
    D3D11_TEXTURE2D_DESC desc{};
    source->GetDesc(&desc);
    if (desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.Width < 2 || desc.Height < 2 ||
        desc.Width > 8192 || desc.Height > 8192) return kInvalid;
    ComPtr<ID3D11Device> device;
    source->GetDevice(&device);
    uint32_t slot = 0;
    ID3D11Texture2D* dst = rdx_win_encoder_acquire_write_slot(raw_encoder, device.Get(), desc.Width, desc.Height, &slot);
    if (!dst) return kFailed;
    ComPtr<ID3D11DeviceContext> ctx;
    device->GetImmediateContext(&ctx);
    ctx->CopyResource(dst, source);
    return rdx_win_encoder_commit_write_slot(raw_encoder, slot, capture_us, dirty_rects, dirty_count);
}

extern "C" uint32_t rdx_win_encoder_submit_texture(void* raw_encoder, ID3D11Texture2D* source, int64_t capture_us) {
    return rdx_win_encoder_submit_texture_dirty(raw_encoder, source, capture_us, nullptr, 0);
}

extern "C" uint32_t rdx_win_encoder_kick(Encoder* encoder) {
    if (!encoder) return kInvalid;
    wake(*encoder);
    return kOk;
}

// Running starts with a key frame from the newest texture when there is one. Stopping returns
// at once: it waits only for an output callback already running, so no callback runs after it
// returns, and a frame still in flight is dropped when it comes out. The encoder thread
// releases the transform once that frame is out (bounded by the watchdog), unless running
// starts again first. Closing a transform takes tens of milliseconds, which a stop on the
// media thread would add to the resume frame's path (§12.4). The newest texture is kept.
extern "C" uint32_t rdx_win_encoder_set_running(Encoder* encoder, int32_t running) {
    if (!encoder) return kInvalid;
    std::unique_lock<std::mutex> guard(encoder->lock);
    encoder->running = running != 0;
    encoder->gate_holding = false;
    if (encoder->running) {
        encoder->force_key = true;
        encoder->pending = encoder->has_newest_frame;
        encoder->pending_refresh = false;
        guard.unlock();
        wake(*encoder);
        return kOk;
    }
    encoder->pending = false;
    encoder->pending_refresh = false;
    encoder->cap_holding = false;
    ++encoder->epoch;
    wake(*encoder);
    // An output callback that stops the encoder is the delivery it would wait for.
    if (std::this_thread::get_id() == encoder->worker.get_id()) return kOk;
    const bool settled = encoder->settled.wait_for(guard, kStopWait, [encoder] { return !encoder->delivering; });
    return settled ? kOk : kBusy;
}

// Under the cap a refresh within the interval is busy and starts nothing; a forced key frame is
// never held, and a capture the cap holds goes at once as that key frame. When a forced key frame
// cannot start right away (in flight or admission gate closed), queue the newest texture as
// pending so still-screen recovery runs immediately once the in-flight frame completes or the gate
// opens.
extern "C" uint32_t rdx_win_encoder_refresh(Encoder* encoder, int32_t force_key) {
    if (!encoder) return kInvalid;
    auto is_busy_or_queued = [&](std::unique_lock<std::mutex>& guard) -> bool {
        if (!encoder->running || !encoder->has_newest_frame) return true;
        if (encoder->in_flight) {
            if (force_key) {
                if (!encoder->pending) {
                    encoder->pending = true;
                    encoder->pending_refresh = false;
                }
                guard.unlock();
                wake(*encoder);
            }
            return true;
        }
        if (encoder->pending) {
            guard.unlock();
            if (force_key) wake(*encoder);
            return true;
        }
        return cap_wait(*encoder, host_time_us()) > 0;
    };
    {
        std::unique_lock<std::mutex> guard(encoder->lock);
        if (force_key) encoder->force_key = true;
        if (is_busy_or_queued(guard)) return kBusy;
    }
    if (!encoder->admission(encoder->context)) {
        if (force_key) {
            bool queued = false;
            {
                std::lock_guard<std::mutex> guard(encoder->lock);
                if (encoder->running && encoder->has_newest_frame) {
                    if (!encoder->pending) {
                        encoder->pending = true;
                        encoder->pending_refresh = false;
                        encoder->gate_holding = !encoder->in_flight;
                    }
                    queued = true;
                }
            }
            if (queued) wake(*encoder);
        }
        return kBusy;
    }
    {
        std::unique_lock<std::mutex> guard(encoder->lock);
        if (is_busy_or_queued(guard)) return kBusy;
        encoder->pending = true;
        encoder->pending_refresh = !force_key;
        ++encoder->stats.refreshes;
    }
    wake(*encoder);
    return kOk;
}

extern "C" uint32_t rdx_win_encoder_set_rate(Encoder* encoder, uint32_t bitrate_bps, uint32_t expected_fps,
                                             uint32_t max_qp) {
    if (!encoder) return kInvalid;
    Config next{bitrate_bps, expected_fps, max_qp, 0, 0, 0, kCodecH264};
    if (!valid_config(next)) return kInvalid;
    std::lock_guard<std::mutex> guard(encoder->lock);
    encoder->config.bitrate_bps = bitrate_bps;
    encoder->config.expected_fps = expected_fps;
    encoder->config.max_qp = max_qp;
    encoder->rate_dirty = true;
    return kOk;
}

// 1 while the bitrate set last waits for a new session, which only a key frame opens: the open
// session refused it mid-stream, or it is the software transform's. A bitrate a hardware session has
// not been given yet is not waiting: the next encode gives it (queue_picture), and only then is a
// refusal known. Read from the encoder's mirrors under the lock, never from the session.
extern "C" int32_t rdx_win_encoder_rate_waiting(Encoder* encoder) {
    if (!encoder) return 0;
    std::lock_guard<std::mutex> guard(encoder->lock);
    const bool is_waiting =
        encoder->session_rate_waiting && transform_bitrate(encoder->config.bitrate_bps) != encoder->session_bitrate;
    return is_waiting ? 1 : 0;
}

// The frame-rate cap: encodes start at most `max_fps` times a second, 0 for none. A capture that
// comes earlier waits as the pending one, replaced by a newer one, until the interval ends; a key
// frame never waits. Above 240 changes nothing and is refused.
extern "C" uint32_t rdx_win_encoder_set_max_fps(Encoder* encoder, uint32_t max_fps) {
    if (!encoder || max_fps > kMaxCapFps) return kInvalid;
    const int64_t interval_us = max_fps ? 1'000'000 / max_fps : 0;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        if (interval_us == encoder->cap_interval_us) return kOk;
        encoder->cap_interval_us = interval_us;
        encoder->cap_next_us = 0;
    }
    // A capture the old cap held may start now, or later under the new one.
    wake(*encoder);
    return kOk;
}

// The codec of the sessions opened from now on. An open session of another codec is closed before the
// next encode, whose output is then a key frame of the new codec. Unavailable for a codec this
// adapter has no hardware encoder transform for, or any but H.264 on the software transform;
// invalid for an unknown one; either leaves the codec as it was. Nothing is encoded by this call.
extern "C" uint32_t rdx_win_encoder_set_codec(Encoder* encoder, uint32_t codec) {
    if (!encoder || !known_codec(codec)) return kInvalid;
    bool is_software = false;
    bool force_mft = false;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        is_software = (encoder->config.flags & kFlagSoftware) != 0;
        force_mft = (encoder->config.flags & kFlagForceMft) != 0;
    }
    if (!codes(is_software, force_mft, codec)) return kUnavailable;
    std::lock_guard<std::mutex> guard(encoder->lock);
    encoder->config.codec = codec;
    return kOk;
}

// The encoded picture's size from the next encode on: a different size opens a new session whose
// first frame is a key frame, as a different texture size does. 0 and 0 returns to the texture's
// own size. Nothing is encoded by this call; the next submitted texture or refresh does it.
extern "C" uint32_t rdx_win_encoder_set_output_size(Encoder* encoder, uint32_t width, uint32_t height) {
    if (!encoder || !valid_output_size(width, height)) return kInvalid;
    std::lock_guard<std::mutex> guard(encoder->lock);
    encoder->config.output_width = width;
    encoder->config.output_height = height;
    return kOk;
}

extern "C" uint32_t rdx_win_encoder_copy_newest(Encoder* encoder, uint8_t* out, size_t capacity, uint32_t* width,
                                                uint32_t* height, int64_t* capture_us) {
    if (!encoder || !width || !height || !capture_us) return kInvalid;
    std::lock_guard<std::mutex> guard(encoder->lock);
    const uint32_t read_slot = encoder->newest_slot % kSharedRingSlots;
    ID3D11Texture2D* enc_tex = encoder->ring[read_slot].enc_texture.Get();
    if (!encoder->has_newest_frame || !enc_tex) return kBusy;
    *width = encoder->newest_width;
    *height = encoder->newest_height;
    *capture_us = encoder->newest_capture_us;
    const size_t stride = static_cast<size_t>(*width) * 4;
    // A null buffer asks for the size and the capture time alone: both are written by here.
    if (!out || capacity < stride * *height) return kInvalid;
    if (!encoder->staging) {
        D3D11_TEXTURE2D_DESC desc{};
        enc_tex->GetDesc(&desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        desc.MiscFlags = 0;
        if (FAILED(encoder->device->CreateTexture2D(&desc, nullptr, &encoder->staging))) return kFailed;
    }
    IDXGIKeyedMutex* enc_mtx = encoder->ring[read_slot].enc_mutex.Get();
    const bool keyed = encoder->is_decoupled.load(std::memory_order_relaxed) && enc_mtx != nullptr;
    if (keyed && enc_mtx->AcquireSync(0, 100) != S_OK) return kFailed;
    encoder->device_context->CopyResource(encoder->staging.Get(), enc_tex);
    if (keyed) enc_mtx->ReleaseSync(0);
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(encoder->device_context->Map(encoder->staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return kFailed;
    for (uint32_t row = 0; row < *height; ++row) {
        std::memcpy(out + row * stride, static_cast<const uint8_t*>(mapped.pData) + row * mapped.RowPitch, stride);
    }
    encoder->device_context->Unmap(encoder->staging.Get(), 0);
    return kOk;
}

// Development fault injection: outputs are discarded until the watchdog stops the encoder.
extern "C" uint32_t rdx_win_encoder_inject_stall(Encoder* encoder) {
    if (!encoder) return kInvalid;
    std::lock_guard<std::mutex> guard(encoder->lock);
    encoder->stall_injected = true;
    return kOk;
}

// Development fault injection: the open session counts as asking for no input, so a frame that
// waits for it starves, and the session is replaced once (handle_starvation).
extern "C" uint32_t rdx_win_encoder_inject_starve(Encoder* encoder) {
    if (!encoder) return kInvalid;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        encoder->starve_injected = true;
    }
    wake(*encoder);
    return kOk;
}

// How many textures were submitted; cheaper than the statistics, for a caller polling it.
extern "C" uint64_t rdx_win_encoder_submitted(Encoder* encoder) {
    if (!encoder) return 0;
    std::lock_guard<std::mutex> guard(encoder->lock);
    return encoder->stats.submitted;
}

extern "C" uint32_t rdx_win_encoder_read_stats(Encoder* encoder, Stats* stats) {
    if (!encoder || !stats) return kInvalid;
    std::lock_guard<std::mutex> guard(encoder->lock);
    *stats = encoder->stats;
    summarize(*encoder, *stats);
    return kOk;
}

// Stops the encoder thread and waits for it, which closes its transform session as destroying does,
// and returns how many of this encoder's transform sessions were left open (leave_open). Only
// rdx_win_encoder_destroy may follow it.
extern "C" uint32_t rdx_win_encoder_join(Encoder* encoder) {
    if (!encoder) return 0;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        encoder->quit = true;
        encoder->running = false;
        encoder->settled.notify_all();
    }
    wake(*encoder);
    if (encoder->worker.joinable()) encoder->worker.join();
    std::lock_guard<std::mutex> guard(encoder->lock);
    return encoder->stats.leaked_sessions;
}

// Stops, releases every texture and the transform. No callback runs after it returns.
extern "C" void rdx_win_encoder_destroy(Encoder* encoder) {
    if (!encoder) return;
    {
        std::lock_guard<std::mutex> guard(encoder->lock);
        encoder->quit = true;
        encoder->running = false;
        encoder->settled.notify_all();
    }
    wake(*encoder);
    if (encoder->worker.joinable()) encoder->worker.join();
    {
        std::lock_guard<std::mutex> guard(encoder->box->lock);
        encoder->box->closed = true;
    }
    delete encoder;
}
