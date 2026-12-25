// The presenter's conversion from a decoded NV12 picture into the buffer its display hands it
// (docs/direct.md §9.5): ID3D11VideoProcessor, with no sharpening, denoising or other automatic processing. The
// picture fills the whole buffer, so a buffer of the picture's own size is a plain colour conversion. Used only on
// the presenter's render thread.
#pragma once

#include <windows.h>

#include <d3d11_1.h>
#include <wrl/client.h>

#include <cstdint>
#include <vector>

#include "windows-dm-decoder.h"

namespace rdx_windows {

class VideoProcessor {
 public:
  VideoProcessor() = default;
  VideoProcessor(const VideoProcessor&) = delete;
  VideoProcessor& operator=(const VideoProcessor&) = delete;

  // Binds to `device`, which the pictures and the buffers given to Convert must be of.
  HRESULT Open(ID3D11Device* device, ID3D11DeviceContext* context);
  void Close();
  // Drops cached views of decoded input surfaces (called when the decoder closes or resets).
  void ClearInputViews();
  // Drops cached views of target surfaces (must be called before resizing a swap chain).
  void ClearOutputViews();
  // Converts `picture` (width x height of its texture's content) into the whole of `target`.
  // Input and output views are cached across calls until ClearInputViews/ClearOutputViews,
  // a dimension change, or Close.
  HRESULT Convert(const DecodedPicture& picture, uint32_t width, uint32_t height, const StreamColour& colour,
                  ID3D11Texture2D* target);

 private:
  struct InputViewEntry {
    ID3D11Texture2D* texture = nullptr;
    UINT subresource = 0;
    Microsoft::WRL::ComPtr<ID3D11VideoProcessorInputView> view;
  };
  struct OutputViewEntry {
    ID3D11Texture2D* texture = nullptr;
    Microsoft::WRL::ComPtr<ID3D11VideoProcessorOutputView> view;
  };
  struct TargetRtvEntry {
    ID3D11Texture2D* texture = nullptr;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> rtv;
  };
  static constexpr size_t kMaxInputViews = 32;
  static constexpr size_t kMaxOutputViews = 8;

  HRESULT Ensure(uint32_t width, uint32_t height, uint32_t out_width, uint32_t out_height);
  HRESULT GetInputView(ID3D11Texture2D* texture, UINT subresource, ID3D11VideoProcessorInputView** out);
  HRESULT GetOutputView(ID3D11Texture2D* target, ID3D11VideoProcessorOutputView** out);
  HRESULT GetTargetRtv(ID3D11Texture2D* target, ID3D11RenderTargetView** out);
  bool EnsureSharpShaders();
  HRESULT EnsureSharpTargets(uint32_t src_w, uint32_t src_h, uint32_t dst_w, uint32_t dst_h);
  HRESULT BlitVideo(const DecodedPicture& picture, uint32_t width, uint32_t height, const StreamColour& colour,
                    ID3D11Texture2D* target, uint32_t target_width, uint32_t target_height);
  HRESULT RunSharpPass(ID3D11Texture2D* target, uint32_t src_w, uint32_t src_h, uint32_t dst_w, uint32_t dst_h);

  Microsoft::WRL::ComPtr<ID3D11Device> device_;
  Microsoft::WRL::ComPtr<ID3D11DeviceContext> context_;
  Microsoft::WRL::ComPtr<ID3D11VideoDevice> video_device_;
  Microsoft::WRL::ComPtr<ID3D11VideoContext1> video_context_;
  Microsoft::WRL::ComPtr<ID3D11VideoProcessorEnumerator> enumerator_;
  Microsoft::WRL::ComPtr<ID3D11VideoProcessor> processor_;
  std::vector<InputViewEntry> input_views_;
  std::vector<OutputViewEntry> output_views_;
  std::vector<TargetRtvEntry> target_rtvs_;
  uint32_t in_width_ = 0, in_height_ = 0, out_width_ = 0, out_height_ = 0;

  // D3D11 2-pass EASU + RCAS sharp upscaler (lazily compiled via d3dcompiler_47.dll).
  bool sharp_init_attempted_ = false;
  bool sharp_ready_ = false;
  Microsoft::WRL::ComPtr<ID3D11VertexShader> sharp_vs_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> easu_ps_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> rcas_ps_;
  Microsoft::WRL::ComPtr<ID3D11RasterizerState> sharp_rs_;
  Microsoft::WRL::ComPtr<ID3D11Buffer> easu_cb_;
  Microsoft::WRL::ComPtr<ID3D11Buffer> rcas_cb_;
  Microsoft::WRL::ComPtr<ID3D11Texture2D> src_rgb_;
  Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> src_rgb_srv_;
  Microsoft::WRL::ComPtr<ID3D11Texture2D> easu_rt_;
  Microsoft::WRL::ComPtr<ID3D11RenderTargetView> easu_rtv_;
  Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> easu_srv_;
  uint32_t sharp_src_w_ = 0, sharp_src_h_ = 0;
  uint32_t sharp_dst_w_ = 0, sharp_dst_h_ = 0;
};

}  // namespace rdx_windows
