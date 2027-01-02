// See windows-dm-decoder.h.
#include "windows-dm-decoder.h"

#include <codecapi.h>
#include <dxgi.h>
#include <mferror.h>
#include <wmcodecdsp.h>

#include <algorithm>
#include <atomic>
#include <cstring>
#include <limits>
#include <mutex>
#include <utility>

#include "debug-line.h"
#include "decode-device.h"

using Microsoft::WRL::ComPtr;

namespace rdx_windows {

namespace {

// The decoder allocates its D3D11 output pool as the stream's reference frames plus this. The presenter holds at most
// two pictures (the newest waiting for the render thread and the one on the layer), so this leaves the decoder room.
constexpr UINT32 kExtraOutputSamples = 4;
// The picture size DecodesInHardware opens its decoder for: the decoder is made again for each stream's own size.
constexpr uint32_t kProbeWidth = 1920, kProbeHeight = 1080;
// Bounded async MFT event-loop limits so a misbehaving or stalled transform never spins or deadlocks.
constexpr int kMaxAsyncEvents = 64;
constexpr ULONGLONG kAsyncNeedInputTimeoutMs = 2000;

// D3D11_DECODER_PROFILE_* (d3d11.h), defined here so that the library needs no dxguid.lib.
constexpr GUID kHevcVldMain = {0x5b11d51b, 0x2f4c, 0x4452, {0xbc, 0xc3, 0x09, 0xf2, 0xa1, 0x16, 0x0c, 0xc0}};
constexpr GUID kHevcVldMain10 = {0x107af0e0, 0xef1a, 0x4d19, {0xab, 0xa8, 0x67, 0xa1, 0x63, 0x07, 0x3d, 0x13}};
constexpr GUID kHevcVldMain444 = {0x4008018f, 0xf537, 0x4b36, {0x98, 0xcf, 0x61, 0xaf, 0x8a, 0x2c, 0x1a, 0x33}};
constexpr GUID kAv1VldProfile0 = {0xb8be4ccb, 0xcf53, 0x46ba, {0x8d, 0x59, 0xd6, 0xb8, 0xa6, 0xda, 0x5d, 0x2a}};
// MFVideoFormat_AV1 (FCC 'AV01'), spelled out so that the build does not depend on an SDK that names it.
constexpr GUID kSubtypeAv1 = {0x31305641, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};

const GUID& SubtypeOf(DecoderCodec codec) {
  switch (codec) {
    case DecoderCodec::kHevc:
    case DecoderCodec::kHevc444: return MFVideoFormat_HEVC;
    case DecoderCodec::kAv1: return kSubtypeAv1;
    case DecoderCodec::kH264: break;
  }
  return MFVideoFormat_H264;
}

const GUID& DefaultOutputSubtypeOf(DecoderCodec codec) {
  if (codec == DecoderCodec::kHevc444) return MFVideoFormat_AYUV;
  return MFVideoFormat_NV12;
}

const char* NameOf(DecoderCodec codec) {
  switch (codec) {
    case DecoderCodec::kHevc: return "HEVC";
    case DecoderCodec::kHevc444: return "HEVC 4:4:4";
    case DecoderCodec::kAv1: return "AV1";
    case DecoderCodec::kH264: break;
  }
  return "H.264";
}

const char* OutputStepName(const GUID& subtype) {
  if (subtype == MFVideoFormat_AYUV) return "SetOutputType AYUV";
  if (subtype == MFVideoFormat_P010) return "SetOutputType P010";
  return "SetOutputType NV12";
}

const char* EnumStepName(DecoderCodec codec) {
  switch (codec) {
    case DecoderCodec::kHevc: return "MFTEnumEx HEVC";
    case DecoderCodec::kHevc444: return "MFTEnumEx HEVC 4:4:4";
    case DecoderCodec::kAv1: return "MFTEnumEx AV1";
    case DecoderCodec::kH264: break;
  }
  return "MFTEnumEx H.264";
}

// Registered decoder MFTs that take `codec` and produce `output_subtype` (or any output when `output_subtype` is
// GUID_NULL), including synchronous, asynchronous and hardware MFTs. Sorted so hardware and synchronous D3D11-capable
// MFTs precede software asynchronous MFTs while preserving MFTEnumEx's merit ordering within each group.
std::vector<ComPtr<IMFActivate>> Decoders(DecoderCodec codec, const GUID& output_subtype) {
  std::vector<ComPtr<IMFActivate>> found;
  MFT_REGISTER_TYPE_INFO input{MFMediaType_Video, SubtypeOf(codec)};
  MFT_REGISTER_TYPE_INFO output{MFMediaType_Video, output_subtype};
  const MFT_REGISTER_TYPE_INFO* output_ptr = output_subtype == GUID_NULL ? nullptr : &output;
  constexpr UINT32 kFlags =
      MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
  IMFActivate** activates = nullptr;
  UINT32 count = 0;
  if (FAILED(MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, kFlags, &input, output_ptr, &activates, &count))) return found;
  for (UINT32 index = 0; index < count; ++index) {
    found.emplace_back(activates[index]);
    activates[index]->Release();
  }
  CoTaskMemFree(activates);
  const auto priority = [](const ComPtr<IMFActivate>& activate) -> int {
    const UINT32 flags = MFGetAttributeUINT32(activate.Get(), MF_TRANSFORM_FLAGS_Attribute, 0);
    if ((flags & MFT_ENUM_FLAG_HARDWARE) != 0) return 0;
    if ((flags & MFT_ENUM_FLAG_SYNCMFT) != 0) return 1;
    return 2;
  };
  std::stable_sort(found.begin(), found.end(), [&](const ComPtr<IMFActivate>& a, const ComPtr<IMFActivate>& b) {
    return priority(a) < priority(b);
  });
  return found;
}

// Whether `device` decodes the D3D11 decoder profile `wanted` to `format` (NV12, P010, or AYUV).
bool DeviceDecodes(ID3D11Device* device, const GUID& wanted, DXGI_FORMAT format) {
  ComPtr<ID3D11VideoDevice> video;
  if (!device || FAILED(device->QueryInterface(IID_PPV_ARGS(&video)))) return false;
  const UINT profiles = video->GetVideoDecoderProfileCount();
  for (UINT index = 0; index < profiles; ++index) {
    GUID profile{};
    if (FAILED(video->GetVideoDecoderProfile(index, &profile)) || profile != wanted) continue;
    BOOL supported = FALSE;
    return SUCCEEDED(video->CheckVideoDecoderFormat(&profile, format, &supported)) && supported;
  }
  return false;
}

// Refcounted IMFAsyncCallback that owns its own manual-reset Win32 event handle so an in-flight BeginGetEvent
// completing during or after MFT shutdown can never touch freed memory or retain a reference cycle, and callers can
// wait on Event() via WaitForMultipleObjects without consuming the readiness state before TakeResult().
class AsyncEventCallback final : public IMFAsyncCallback {
 public:
  AsyncEventCallback() : ready_(CreateEventW(nullptr, TRUE, FALSE, nullptr)) {}
  ~AsyncEventCallback() {
    if (ready_) CloseHandle(ready_);
  }
  AsyncEventCallback(const AsyncEventCallback&) = delete;
  AsyncEventCallback& operator=(const AsyncEventCallback&) = delete;

  bool Valid() const { return ready_ != nullptr; }
  HANDLE Event() const { return ready_; }

  ComPtr<IMFAsyncResult> TakeResult() {
    std::lock_guard<std::mutex> guard(mutex_);
    ComPtr<IMFAsyncResult> out;
    out.Swap(result_);
    if (ready_) ResetEvent(ready_);
    return out;
  }

  void Close() {
    ComPtr<IMFAsyncResult> dropped;
    {
      std::lock_guard<std::mutex> guard(mutex_);
      closed_ = true;
      dropped.Swap(result_);
      if (ready_) ResetEvent(ready_);
    }
  }

  STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
    if (!ppv) return E_POINTER;
    if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFAsyncCallback)) {
      *ppv = static_cast<IMFAsyncCallback*>(this);
      AddRef();
      return S_OK;
    }
    *ppv = nullptr;
    return E_NOINTERFACE;
  }

  STDMETHODIMP_(ULONG) AddRef() override { return ref_count_.fetch_add(1, std::memory_order_relaxed) + 1; }

  STDMETHODIMP_(ULONG) Release() override {
    const ULONG count = ref_count_.fetch_sub(1, std::memory_order_acq_rel) - 1;
    if (count == 0) delete this;
    return count;
  }

  STDMETHODIMP GetParameters(DWORD*, DWORD*) override { return E_NOTIMPL; }

  STDMETHODIMP Invoke(IMFAsyncResult* result) override {
    {
      std::lock_guard<std::mutex> guard(mutex_);
      if (closed_) return S_OK;
      result_ = result;
    }
    if (ready_) SetEvent(ready_);
    return S_OK;
  }

 private:
  std::atomic<ULONG> ref_count_{1};
  HANDLE ready_ = nullptr;
  std::mutex mutex_;
  ComPtr<IMFAsyncResult> result_;
  bool closed_ = false;
};

ULONG ComRefCount(IUnknown* object) {
  object->AddRef();
  return object->Release();
}

struct AdapterDeviceKey {
  ID3D11Device* device = nullptr;
  LUID adapter_luid{};
  bool valid = false;
};

bool SameLuid(LUID a, LUID b) { return a.LowPart == b.LowPart && a.HighPart == b.HighPart; }

AdapterDeviceKey QueryDeviceKey(IMFDXGIDeviceManager* manager) {
  AdapterDeviceKey key{};
  if (!manager) return key;
  HANDLE handle = nullptr;
  if (FAILED(manager->OpenDeviceHandle(&handle))) return key;
  ComPtr<ID3D11Device> dev;
  if (SUCCEEDED(manager->GetVideoService(handle, IID_PPV_ARGS(&dev))) && dev) {
    key.device = dev.Get();
    ComPtr<IDXGIDevice> dxgi_dev;
    ComPtr<IDXGIAdapter> adapter;
    DXGI_ADAPTER_DESC desc{};
    if (SUCCEEDED(dev.As(&dxgi_dev)) && SUCCEEDED(dxgi_dev->GetAdapter(&adapter)) &&
        SUCCEEDED(adapter->GetDesc(&desc))) {
      key.adapter_luid = desc.AdapterLuid;
      key.valid = true;
    }
  }
  manager->CloseDeviceHandle(handle);
  return key;
}

}  // namespace

class VideoDecoder::AsyncEventPump {
 public:
  ~AsyncEventPump() { Reset(); }

  HRESULT Init(IMFMediaEventGenerator* generator) {
    Reset();
    if (!generator) return E_POINTER;
    ComPtr<AsyncEventCallback> callback;
    callback.Attach(new AsyncEventCallback());
    if (!callback->Valid()) return HRESULT_FROM_WIN32(GetLastError());
    generator_ = generator;
    callback_ = std::move(callback);
    in_flight_ = false;
    return S_OK;
  }

  HANDLE Event() const { return callback_ ? callback_->Event() : nullptr; }

  HRESULT Arm() {
    if (!generator_ || !callback_) return E_UNEXPECTED;
    if (in_flight_) return S_OK;
    const HRESULT hr = generator_->BeginGetEvent(callback_.Get(), nullptr);
    if (FAILED(hr)) return hr;
    in_flight_ = true;
    return S_OK;
  }

  // Waits up to `timeout_ms` for the next event from the async MFT.
  // Returns MF_E_NO_EVENTS_AVAILABLE if `timeout_ms` elapses without an event.
  HRESULT NextEvent(DWORD timeout_ms, ComPtr<IMFMediaEvent>& out_event) {
    out_event.Reset();
    const HRESULT armed = Arm();
    if (FAILED(armed)) return armed;
    const DWORD wait = WaitForSingleObject(callback_->Event(), timeout_ms);
    if (wait == WAIT_TIMEOUT) return MF_E_NO_EVENTS_AVAILABLE;
    if (wait != WAIT_OBJECT_0) return E_FAIL;
    ComPtr<IMFAsyncResult> result = callback_->TakeResult();
    in_flight_ = false;
    if (!result) return E_UNEXPECTED;
    return generator_->EndGetEvent(result.Get(), &out_event);
  }

  void Reset() {
    if (callback_) callback_->Close();
    generator_.Reset();
    callback_.Reset();
    in_flight_ = false;
  }

 private:
  ComPtr<IMFMediaEventGenerator> generator_;
  ComPtr<AsyncEventCallback> callback_;
  bool in_flight_ = false;
};

VideoDecoder::VideoDecoder() = default;
VideoDecoder::~VideoDecoder() {
  Close();
  ClearActivateCache();
}

void VideoDecoder::ClearActivateCache() { activate_cache_.clear(); }

HANDLE VideoDecoder::AsyncEventHandle() const {
  return (is_async_ && async_pump_) ? async_pump_->Event() : nullptr;
}

HRESULT VideoDecoder::ArmAsyncEvent() {
  if (!is_async_ || !async_pump_) return S_OK;
  return async_pump_->Arm();
}

HRESULT VideoDecoder::DrainReady(std::vector<DecodedPicture>& out) {
  if (!decoder_) return E_UNEXPECTED;
  return Drain(out);
}

bool DecodesInHardware(ID3D11Device* device, DecoderCodec codec) {
  if (codec == DecoderCodec::kH264) return true;
  bool device_supported = false;
  switch (codec) {
    case DecoderCodec::kHevc:
      device_supported =
          DeviceDecodes(device, kHevcVldMain, DXGI_FORMAT_NV12) || DeviceDecodes(device, kHevcVldMain10, DXGI_FORMAT_P010);
      break;
    case DecoderCodec::kHevc444:
      device_supported = DeviceDecodes(device, kHevcVldMain444, DXGI_FORMAT_AYUV);
      break;
    case DecoderCodec::kAv1:
      device_supported = DeviceDecodes(device, kAv1VldProfile0, DXGI_FORMAT_NV12);
      break;
    case DecoderCodec::kH264: return true;
  }
  if (!device_supported) return false;
  // A registered transform is not yet one that opens on this device: open one the way a stream's key frame does, on
  // a device manager of this device (requiring MFVideoFormat_AYUV for kHevc444), and let it go again.
  const HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
  bool is_opened = false;
  {
    DecodeDevice probe;
    VideoDecoder decoder;
    const HRESULT adopted = probe.Adopt(device);
    const HRESULT hr = FAILED(adopted) ? adopted : decoder.Open(probe.manager.Get(), codec, kProbeWidth, kProbeHeight);
    is_opened = SUCCEEDED(hr);
    if (!is_opened)
      DebugLine("%s is not offered: no %s decoder opened on the device (%s, 0x%08lx)", NameOf(codec), NameOf(codec),
                FAILED(adopted) ? "device manager" : decoder.FailedStep(), static_cast<unsigned long>(hr));
  }
  if (SUCCEEDED(com)) CoUninitialize();
  return is_opened;
}

HRESULT VideoDecoder::Open(IMFDXGIDeviceManager* manager, DecoderCodec codec, uint32_t width, uint32_t height,
                           const GUID& preferred_output) {
  Close();
  const GUID wanted_output = preferred_output == GUID_NULL ? DefaultOutputSubtypeOf(codec) : preferred_output;
  if (codec == DecoderCodec::kH264) {
    ComPtr<IMFTransform> decoder;
    const HRESULT hr = CoCreateInstance(CLSID_CMSH264DecoderMFT, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&decoder));
    if (FAILED(hr)) {
      failed_step_ = "CoCreateInstance";
      return hr;
    }
    return OpenCandidate(manager, std::move(decoder), nullptr, codec, width, height, wanted_output);
  }

  const AdapterDeviceKey key = QueryDeviceKey(manager);
  if (key.valid) {
    for (auto it = activate_cache_.begin(); it != activate_cache_.end(); ++it) {
      if (it->codec == codec && it->preferred_output == wanted_output && it->device == key.device &&
          SameLuid(it->adapter_luid, key.adapter_luid) && it->activate) {
        ComPtr<IMFActivate> cached = it->activate;
        ComPtr<IMFTransform> made;
        HRESULT hr = cached->ActivateObject(IID_PPV_ARGS(&made));
        if (SUCCEEDED(hr)) {
          hr = OpenCandidate(manager, std::move(made), cached, codec, width, height, wanted_output);
          if (SUCCEEDED(hr)) return S_OK;
        } else {
          cached->ShutdownObject();
        }
        activate_cache_.erase(it);
        break;
      }
    }
  }

  HRESULT last_hr = MF_E_TOPO_CODEC_NOT_FOUND;
  const char* last_step = EnumStepName(codec);
  const auto try_list = [&](const std::vector<ComPtr<IMFActivate>>& candidates) -> bool {
    for (const ComPtr<IMFActivate>& candidate : candidates) {
      ComPtr<IMFTransform> made;
      HRESULT hr = candidate->ActivateObject(IID_PPV_ARGS(&made));
      if (FAILED(hr)) {
        last_hr = hr;
        last_step = "ActivateObject";
        candidate->ShutdownObject();
        continue;
      }
      hr = OpenCandidate(manager, std::move(made), candidate, codec, width, height, wanted_output);
      if (SUCCEEDED(hr)) {
        if (key.valid) {
          for (auto it = activate_cache_.begin(); it != activate_cache_.end();) {
            if (it->device != key.device || !SameLuid(it->adapter_luid, key.adapter_luid) ||
                (it->codec == codec && it->preferred_output == wanted_output)) {
              it = activate_cache_.erase(it);
            } else {
              ++it;
            }
          }
          if (activate_cache_.size() >= kMaxActivateCache) activate_cache_.erase(activate_cache_.begin());
          activate_cache_.push_back(CachedActivate{codec, wanted_output, key.adapter_luid, key.device, candidate});
        }
        return true;
      }
      last_hr = hr;
      last_step = failed_step_ ? failed_step_ : EnumStepName(codec);
    }
    return false;
  };

  if (try_list(Decoders(codec, wanted_output))) return S_OK;
  // Some MFTs support P010 or AYUV dynamically via GetOutputAvailableType without advertising it in MFTEnumEx.
  if (wanted_output != MFVideoFormat_NV12 && try_list(Decoders(codec, GUID_NULL))) return S_OK;
  failed_step_ = last_step;
  return last_hr;
}

HRESULT VideoDecoder::OpenCandidate(IMFDXGIDeviceManager* manager, ComPtr<IMFTransform> decoder,
                                    ComPtr<IMFActivate> activate, DecoderCodec codec, uint32_t width, uint32_t height,
                                    const GUID& preferred_output) {
  const auto fail = [&](const char* step, HRESULT hr) {
    failed_step_ = step;
    if (async_pump_) async_pump_->Reset();
    async_pump_.reset();
    is_async_ = false;
    pending_need_input_ = 0;
    decoder_.Reset();
    decoder.Reset();
    if (activate_) activate_->ShutdownObject();
    activate_.Reset();
    if (activate) activate->ShutdownObject();
    activate.Reset();
    return hr;
  };

  HRESULT hr = S_OK;
  ComPtr<IMFAttributes> attributes;
  if (FAILED(hr = decoder->GetAttributes(&attributes))) return fail("GetAttributes", hr);
  if (MFGetAttributeUINT32(attributes.Get(), MF_SA_D3D11_AWARE, FALSE) != TRUE)
    return fail("MF_SA_D3D11_AWARE", MF_E_UNSUPPORTED_D3D_TYPE);
  const bool is_async = MFGetAttributeUINT32(attributes.Get(), MF_TRANSFORM_ASYNC, FALSE) == TRUE;
  if (is_async) {
    if (FAILED(hr = attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE)))
      return fail("MF_TRANSFORM_ASYNC_UNLOCK", hr);
  }
  if (FAILED(hr = attributes->SetUINT32(MF_LOW_LATENCY, TRUE))) return fail("MF_LOW_LATENCY", hr);
  ComPtr<ICodecAPI> codec_api;
  if (SUCCEEDED(decoder.As(&codec_api))) {
    // The decoder takes this property as VT_UI4, not the VT_BOOL the encoders use.
    VARIANT low_latency;
    VariantInit(&low_latency);
    low_latency.vt = VT_UI4;
    low_latency.ulVal = TRUE;
    hr = codec_api->SetValue(&CODECAPI_AVLowLatencyMode, &low_latency);
    // MF_LOW_LATENCY above asks the same of a decoder that does not take this one; an HEVC or AV1 decoder other than
    // Microsoft's H.264 one may refuse it, and decodes all the same.
    if (FAILED(hr) && codec == DecoderCodec::kH264) return fail("CODECAPI_AVLowLatencyMode", hr);
    if (FAILED(hr))
      DebugLine("the %s decoder refused CODECAPI_AVLowLatencyMode (0x%08lx); it runs with MF_LOW_LATENCY alone",
                NameOf(codec), static_cast<unsigned long>(hr));
  }
  if (FAILED(hr = decoder->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, reinterpret_cast<ULONG_PTR>(manager))))
    return fail("MFT_MESSAGE_SET_D3D_MANAGER", hr);
  ComPtr<IMFAttributes> output_attributes;
  if (SUCCEEDED(decoder->GetOutputStreamAttributes(0, &output_attributes)))
    output_attributes->SetUINT32(MF_SA_MINIMUM_OUTPUT_SAMPLE_COUNT, kExtraOutputSamples);

  ComPtr<IMFMediaType> input;
  if (FAILED(hr = MFCreateMediaType(&input))) return fail("MFCreateMediaType", hr);
  input->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
  input->SetGUID(MF_MT_SUBTYPE, SubtypeOf(codec));
  input->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
  MFSetAttributeSize(input.Get(), MF_MT_FRAME_SIZE, width, height);
  // Signal the HEVC profile on the input media type so Media Foundation's HEVC decoder enumerates the matching output
  // subtype (AYUV for Main 4:4:4, P010 for Main 10) before the first bitstream SPS arrives.
  if (codec == DecoderCodec::kHevc444 || preferred_output == MFVideoFormat_AYUV) {
    input->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_444_8);
  } else if (codec == DecoderCodec::kHevc && preferred_output == MFVideoFormat_P010) {
    input->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_10);
  }
  if (FAILED(hr = decoder->SetInputType(0, input.Get(), 0))) return fail("SetInputType", hr);

  decoder_ = std::move(decoder);
  activate_ = std::move(activate);
  codec_ = codec;
  preferred_output_ = preferred_output;
  if (FAILED(hr = SetOutputTypeForCodec())) return fail(OutputStepName(preferred_output_), hr);

  MFT_OUTPUT_STREAM_INFO info{};
  if (SUCCEEDED(decoder_->GetOutputStreamInfo(0, &info)))
    provides_samples_ = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
  // Without D3D-provided samples there are no textures to present; the presenter needs them.
  if (!provides_samples_) return fail("MFT_OUTPUT_STREAM_PROVIDES_SAMPLES", MF_E_UNSUPPORTED_D3D_TYPE);

  if (is_async) {
    ComPtr<IMFMediaEventGenerator> generator;
    if (FAILED(hr = decoder_.As(&generator))) return fail("IMFMediaEventGenerator", hr);
    auto pump = std::make_unique<AsyncEventPump>();
    if (FAILED(hr = pump->Init(generator.Get()))) return fail("AsyncEventPump", hr);
    async_pump_ = std::move(pump);
    is_async_ = true;
    pending_need_input_ = 0;
  }

  if (FAILED(hr = decoder_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)) ||
      FAILED(hr = decoder_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)))
    return fail("start streaming", hr);
  failed_step_ = nullptr;
  return S_OK;
}

void VideoDecoder::Close() {
  if (decoder_) {
    decoder_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
    decoder_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
    decoder_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
    decoder_->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
  }
  if (async_pump_) async_pump_->Reset();
  async_pump_.reset();
  is_async_ = false;
  pending_need_input_ = 0;
  decoder_.Reset();
  if (activate_) activate_->ShutdownObject();
  activate_.Reset();
  input_pool_.clear();
}

HRESULT VideoDecoder::SetOutputType(const GUID& preferred_subtype, bool allow_p010_fallback) {
  ComPtr<IMFMediaType> p010_candidate;
  for (DWORD index = 0;; ++index) {
    ComPtr<IMFMediaType> type;
    const HRESULT hr = decoder_->GetOutputAvailableType(0, index, &type);
    if (FAILED(hr)) {
      if (allow_p010_fallback && p010_candidate) return decoder_->SetOutputType(0, p010_candidate.Get(), 0);
      return hr;  // MF_E_NO_MORE_TYPES: requested subtype not on offer
    }
    GUID subtype{};
    if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype))) continue;
    if (subtype == preferred_subtype) {
      if (SUCCEEDED(decoder_->SetOutputType(0, type.Get(), 0))) return S_OK;
      continue;
    }
    if (allow_p010_fallback && !p010_candidate && subtype == MFVideoFormat_P010) {
      p010_candidate = std::move(type);
    }
  }
}

HRESULT VideoDecoder::SetOutputTypeForCodec() {
  const bool allow_p010_fallback =
      preferred_output_ == MFVideoFormat_NV12 && (codec_ == DecoderCodec::kHevc || codec_ == DecoderCodec::kAv1);
  return SetOutputType(preferred_output_, allow_p010_fallback);
}

HRESULT VideoDecoder::AcquireInputSample(size_t size, ComPtr<IMFSample>& sample, ComPtr<IMFMediaBuffer>& buffer) {
  if (size > (std::numeric_limits<DWORD>::max)()) return E_INVALIDARG;
  const DWORD wanted = static_cast<DWORD>(size);
  // Reuse a pooled sample/buffer only when nothing else (in particular, the MFT) holds a reference to either.
  for (InputSlot& slot : input_pool_) {
    if (!slot.sample || !slot.buffer) continue;
    if (ComRefCount(slot.sample.Get()) != 1 || ComRefCount(slot.buffer.Get()) != 2) continue;
    if (slot.capacity < wanted) {
      const DWORD grown = (std::max)(wanted, slot.capacity <= ((std::numeric_limits<DWORD>::max)() / 3) * 2
                                                 ? slot.capacity + slot.capacity / 2
                                                 : wanted);
      ComPtr<IMFMediaBuffer> resized;
      HRESULT hr = MFCreateMemoryBuffer(grown, &resized);
      if (FAILED(hr)) return hr;
      if (FAILED(hr = slot.sample->RemoveAllBuffers()) || FAILED(hr = slot.sample->AddBuffer(resized.Get()))) {
        slot = InputSlot{};
        return hr;
      }
      slot.buffer = std::move(resized);
      slot.capacity = grown;
    }
    slot.sample->DeleteAllItems();
    sample = slot.sample;
    buffer = slot.buffer;
    return S_OK;
  }
  ComPtr<IMFMediaBuffer> created_buffer;
  HRESULT hr = MFCreateMemoryBuffer(wanted, &created_buffer);
  if (FAILED(hr)) return hr;
  ComPtr<IMFSample> created_sample;
  if (FAILED(hr = MFCreateSample(&created_sample))) return hr;
  if (FAILED(hr = created_sample->AddBuffer(created_buffer.Get()))) return hr;
  if (input_pool_.size() < kMaxInputPool) {
    input_pool_.push_back(InputSlot{created_sample, created_buffer, wanted});
  }
  sample = std::move(created_sample);
  buffer = std::move(created_buffer);
  return S_OK;
}

HRESULT VideoDecoder::Decode(const uint8_t* data, size_t size, uint64_t token, std::vector<DecodedPicture>& out) {
  if (!decoder_) return E_UNEXPECTED;
  ComPtr<IMFSample> sample;
  ComPtr<IMFMediaBuffer> buffer;
  HRESULT hr = AcquireInputSample(size, sample, buffer);
  if (FAILED(hr)) return hr;
  BYTE* bytes = nullptr;
  if (FAILED(hr = buffer->Lock(&bytes, nullptr, nullptr))) return hr;
  if (size > 0) memcpy(bytes, data, size);
  buffer->Unlock();
  buffer->SetCurrentLength(static_cast<DWORD>(size));
  sample->SetSampleTime(static_cast<LONGLONG>(token));

  if (is_async_) {
    if (!async_pump_) return E_UNEXPECTED;
    // Drain any immediately queued events (harvesting completed outputs and METransformNeedInput)
    // before waiting for an input slot.
    if (FAILED(hr = DrainAsync(out, false))) return hr;
    const ULONGLONG start = GetTickCount64();
    for (int count = 0; pending_need_input_ == 0 && count < kMaxAsyncEvents; ++count) {
      const ULONGLONG elapsed = GetTickCount64() - start;
      if (elapsed >= kAsyncNeedInputTimeoutMs) return MF_E_NOTACCEPTING;
      ComPtr<IMFMediaEvent> event;
      const HRESULT waited = async_pump_->NextEvent(static_cast<DWORD>(kAsyncNeedInputTimeoutMs - elapsed), event);
      if (waited == MF_E_NO_EVENTS_AVAILABLE) return MF_E_NOTACCEPTING;
      if (FAILED(waited)) return waited;
      bool drain_complete = false;
      if (FAILED(hr = DispatchAsyncEvent(event.Get(), out, drain_complete))) return hr;
      if (drain_complete) break;
    }
    if (pending_need_input_ == 0) return MF_E_NOTACCEPTING;
    --pending_need_input_;
    hr = decoder_->ProcessInput(0, sample.Get(), 0);
    if (FAILED(hr)) return hr;
    // Non-blocking drain + re-arm: let DecodeLoop pipeline subsequent frames and wake immediately
    // on AsyncEventHandle() when the hardware finishes decoding, instead of stalling 16-50 ms here.
    if (FAILED(hr = DrainAsync(out, false))) return hr;
    return async_pump_->Arm();
  }

  hr = decoder_->ProcessInput(0, sample.Get(), 0);
  if (hr == MF_E_NOTACCEPTING) {
    if (FAILED(hr = Drain(out))) return hr;
    hr = decoder_->ProcessInput(0, sample.Get(), 0);
  }
  if (FAILED(hr)) return hr;
  return Drain(out);
}

HRESULT VideoDecoder::PullOutput(std::vector<DecodedPicture>& out, bool& need_more_input) {
  need_more_input = false;
  MFT_OUTPUT_DATA_BUFFER output{};
  DWORD status = 0;
  HRESULT hr = decoder_->ProcessOutput(0, 1, &output, &status);
  if (output.pEvents) output.pEvents->Release();
  if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
    if (output.pSample) output.pSample->Release();
    need_more_input = true;
    return S_OK;
  }
  if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
    if (output.pSample) output.pSample->Release();
    if (FAILED(hr = SetOutputTypeForCodec())) return hr;
    MFT_OUTPUT_STREAM_INFO info{};
    if (SUCCEEDED(decoder_->GetOutputStreamInfo(0, &info))) {
      provides_samples_ =
          (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
    }
    if (!provides_samples_) return MF_E_UNSUPPORTED_D3D_TYPE;
    ++stream_epoch_;
    return S_OK;
  }
  ComPtr<IMFSample> sample;
  sample.Attach(output.pSample);
  if (FAILED(hr)) return hr;
  if (!sample) return E_UNEXPECTED;
  ComPtr<IMFMediaBuffer> buffer;
  ComPtr<IMFDXGIBuffer> dxgi;
  DecodedPicture picture;
  LONGLONG time = 0;
  if (FAILED(hr = sample->GetBufferByIndex(0, &buffer)) || FAILED(hr = buffer.As(&dxgi)) ||
      FAILED(hr = dxgi->GetResource(IID_PPV_ARGS(&picture.texture))) ||
      FAILED(hr = dxgi->GetSubresourceIndex(&picture.subresource)) || FAILED(hr = sample->GetSampleTime(&time)))
    return hr;
  picture.sample = sample;
  picture.token = static_cast<uint64_t>(time);
  picture.stream_epoch = stream_epoch_;
  out.push_back(std::move(picture));
  return S_OK;
}

HRESULT VideoDecoder::DispatchAsyncEvent(IMFMediaEvent* event, std::vector<DecodedPicture>& out, bool& drain_complete) {
  drain_complete = false;
  HRESULT event_status = S_OK;
  HRESULT hr = event->GetStatus(&event_status);
  if (FAILED(hr)) return hr;
  if (FAILED(event_status)) return event_status;
  MediaEventType type = MEUnknown;
  if (FAILED(hr = event->GetType(&type))) return hr;
  if (type == METransformNeedInput) {
    ++pending_need_input_;
  } else if (type == METransformHaveOutput) {
    bool need_more = false;
    return PullOutput(out, need_more);
  } else if (type == METransformDrainComplete) {
    drain_complete = true;
  }
  return S_OK;
}

HRESULT VideoDecoder::Drain(std::vector<DecodedPicture>& out) {
  if (is_async_) return DrainAsync(out, false);
  int stream_changes = 0;
  for (;;) {
    bool need_more = false;
    const uint64_t epoch_before = stream_epoch_;
    const size_t count_before = out.size();
    const HRESULT hr = PullOutput(out, need_more);
    if (FAILED(hr)) return hr;
    if (need_more) return S_OK;
    if (out.size() == count_before && stream_epoch_ != epoch_before) {
      if (++stream_changes >= 8) return MF_E_TRANSFORM_STREAM_CHANGE;
    } else {
      stream_changes = 0;
    }
  }
}

HRESULT VideoDecoder::DrainAsync(std::vector<DecodedPicture>& out, bool /*wait_for_output*/) {
  if (!async_pump_) return E_UNEXPECTED;
  for (int count = 0; count < kMaxAsyncEvents; ++count) {
    ComPtr<IMFMediaEvent> event;
    const HRESULT hr = async_pump_->NextEvent(0, event);
    if (hr == MF_E_NO_EVENTS_AVAILABLE) return S_OK;
    if (FAILED(hr)) return hr;
    bool drain_complete = false;
    const HRESULT handled = DispatchAsyncEvent(event.Get(), out, drain_complete);
    if (FAILED(handled)) return handled;
    if (drain_complete) return S_OK;
  }
  return S_OK;
}

}  // namespace rdx_windows
