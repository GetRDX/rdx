// The Media Foundation decoder of the Windows Direct media presenter (docs/direct.md §9.5), D3D11-aware on the
// presenter's device, in low-latency mode, producing NV12, P010 (10-bit 4:2:0) or AYUV (8-bit 4:4:4) textures: for
// H.264 the Microsoft H264 Video Decoder MFT, for HEVC, HEVC 4:4:4 and AV1 the first D3D11-aware synchronous or
// asynchronous hardware decoder MFT of the codec that opens on the device. Used only on the presenter's decode thread.
#pragma once

#include <windows.h>

#include <d3d11.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <wrl/client.h>

#include <cstdint>
#include <memory>
#include <vector>

namespace rdx_windows {

enum class DecoderCodec { kH264, kHevc, kAv1, kHevc444 };

// Whether HEVC, HEVC 4:4:4 or AV1 can be decoded in hardware on `device`: the device decodes the codec's profile to
// its texture format (HEVC Main/NV12 or Main10/P010, HEVC Main 4:4:4/AYUV, AV1 Profile 0/NV12), and a VideoDecoder of
// the codec opens on a device manager of it with every step of Open (a D3D11-aware synchronous or asynchronous
// hardware decoder MFT of the codec given the manager, the codec's input type, matching output subtype and D3D11
// samples) and is closed again. A failure is written to the debugger's output. Any thread on which Media Foundation is
// started; it costs one decoder's open, so a caller keeps the answer for the device. H.264 is not asked: every
// presenter decodes it.
bool DecodesInHardware(ID3D11Device* device, DecoderCodec codec);

// Colour of a stream as its SPS VUI describes it; untagged streams are BT.601 limited range (docs/direct.md §8.1).
struct StreamColour {
  bool bt709 = false;
  bool full_range = false;
};

// One decoded picture. Holding it keeps its texture out of the decoder's pool.
struct DecodedPicture {
  Microsoft::WRL::ComPtr<IMFSample> sample;
  Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
  UINT subresource = 0;
  uint64_t token = 0;  // the decoder's output timestamp; equals Decode's token only for streams that cannot reorder
  uint64_t stream_epoch = 0;
};

class VideoDecoder {
 public:
  VideoDecoder();
  VideoDecoder(const VideoDecoder&) = delete;
  VideoDecoder& operator=(const VideoDecoder&) = delete;
  ~VideoDecoder();

  // Opens a decoder of `codec` for pictures of `width` x `height` on `manager`'s device. When `preferred_output` is
  // GUID_NULL, selects MFVideoFormat_AYUV for kHevc444 and MFVideoFormat_NV12 (with P010 fallback on stream change for
  // HEVC/AV1) otherwise.
  HRESULT Open(IMFDXGIDeviceManager* manager, DecoderCodec codec, uint32_t width, uint32_t height,
               const GUID& preferred_output = GUID_NULL);
  void Close();
  void ClearActivateCache();
  bool IsOpen() const { return decoder_ != nullptr; }
  bool IsAsync() const { return is_async_; }
  // Manual-reset Win32 event signaled whenever an async MFT event is ready to dispatch; null for sync MFTs.
  HANDLE AsyncEventHandle() const;
  // Ensures an async BeginGetEvent is armed so AsyncEventHandle() will signal on the next MFT event.
  HRESULT ArmAsyncEvent();
  // Non-blockingly drains any pictures the decoder has ready now (without submitting new input).
  HRESULT DrainReady(std::vector<DecodedPicture>& out);
  // Incremented on MF_E_TRANSFORM_STREAM_CHANGE so callers can drop cached views of previous surface pools.
  uint64_t StreamEpoch() const { return stream_epoch_; }
  // The step at which the last Open failed, for diagnostics; null after a successful Open.
  const char* FailedStep() const { return failed_step_; }

  // Submits one access unit (Annex-B for H.264 and HEVC, a temporal unit of sized OBUs for AV1) and appends every
  // picture the decoder has ready. In low-latency mode a picture
  // comes out with its own access unit when the SPS says no frame is reordered (H.264 VUI max_num_reorder_frames 0, as
  // VideoToolbox without frame reordering and Baseline Media Foundation streams signal; HEVC sps_max_num_reorder_pics
  // 0); otherwise one access unit later.
  HRESULT Decode(const uint8_t* data, size_t size, uint64_t token, std::vector<DecodedPicture>& out);

 private:
  class AsyncEventPump;

  HRESULT OpenCandidate(IMFDXGIDeviceManager* manager, Microsoft::WRL::ComPtr<IMFTransform> decoder,
                        Microsoft::WRL::ComPtr<IMFActivate> activate, DecoderCodec codec, uint32_t width,
                        uint32_t height, const GUID& preferred_output);
  HRESULT SetOutputType(const GUID& preferred_subtype, bool allow_p010_fallback);
  HRESULT SetOutputTypeForCodec();
  HRESULT PullOutput(std::vector<DecodedPicture>& out, bool& need_more_input);
  HRESULT DispatchAsyncEvent(IMFMediaEvent* event, std::vector<DecodedPicture>& out, bool& drain_complete);
  HRESULT Drain(std::vector<DecodedPicture>& out);
  HRESULT DrainAsync(std::vector<DecodedPicture>& out, bool wait_for_output);
  HRESULT AcquireInputSample(size_t size, Microsoft::WRL::ComPtr<IMFSample>& sample,
                             Microsoft::WRL::ComPtr<IMFMediaBuffer>& buffer);

  struct InputSlot {
    Microsoft::WRL::ComPtr<IMFSample> sample;
    Microsoft::WRL::ComPtr<IMFMediaBuffer> buffer;
    DWORD capacity = 0;
  };
  struct CachedActivate {
    DecoderCodec codec = DecoderCodec::kH264;
    GUID preferred_output = GUID_NULL;
    LUID adapter_luid{};
    ID3D11Device* device = nullptr;
    Microsoft::WRL::ComPtr<IMFActivate> activate;
  };
  static constexpr size_t kMaxInputPool = 8;
  static constexpr size_t kMaxActivateCache = 8;

  Microsoft::WRL::ComPtr<IMFTransform> decoder_;
  // The activation object an enumerated decoder came from, shut down with it; none for the H.264 decoder.
  Microsoft::WRL::ComPtr<IMFActivate> activate_;
  std::vector<CachedActivate> activate_cache_;
  std::unique_ptr<AsyncEventPump> async_pump_;
  std::vector<InputSlot> input_pool_;
  DecoderCodec codec_ = DecoderCodec::kH264;
  GUID preferred_output_ = MFVideoFormat_NV12;
  uint64_t stream_epoch_ = 0;
  uint32_t pending_need_input_ = 0;
  bool is_async_ = false;
  bool provides_samples_ = true;
  const char* failed_step_ = nullptr;
};

}  // namespace rdx_windows
