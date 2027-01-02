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
  struct Nv12SrvEntry {
    ID3D11Texture2D* texture = nullptr;
    UINT subresource = 0;
    bool is_array = false;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> y_srv;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> uv_srv;
  };
  struct EasuCbData {
    float ratio_x;
    float ratio_y;
    int32_t source_max_x;
    int32_t source_max_y;
  };
  struct RcasCbData {
    float attenuation;
    float pad;
    int32_t enlarged_max_x;
    int32_t enlarged_max_y;
  };
  struct EasuYCbData {
    float ratio_x;
    float ratio_y;
    int32_t source_max_x;
    int32_t source_max_y;
    float black;
    float gain;
    float pad0;
    float pad1;
  };
  struct RcasNv12CbData {
    float r_cb;
    float r_cr;
    float g_cb;
    float g_cr;
    float b_cb;
    float b_cr;
    float cbcr_offset;
    float attenuation;
    float uv_scale_x;
    float uv_scale_y;
    float uv_offset_x;
    float uv_offset_y;
    float uv_min_x;
    float uv_min_y;
    float uv_max_x;
    float uv_max_y;
    int32_t enlarged_max_x;
    int32_t enlarged_max_y;
    int32_t pad0;
    int32_t pad1;
  };
  static constexpr size_t kMaxInputViews = 32;
  static constexpr size_t kMaxOutputViews = 8;

  HRESULT Ensure(uint32_t width, uint32_t height, uint32_t out_width, uint32_t out_height);
  HRESULT GetInputView(ID3D11Texture2D* texture, UINT subresource, ID3D11VideoProcessorInputView** out);
  HRESULT GetOutputView(ID3D11Texture2D* target, ID3D11VideoProcessorOutputView** out);
  HRESULT GetTargetRtv(ID3D11Texture2D* target, ID3D11RenderTargetView** out);
  HRESULT GetNv12Srvs(ID3D11Texture2D* texture, UINT subresource, const D3D11_TEXTURE2D_DESC& desc,
                      ID3D11ShaderResourceView** out_y, ID3D11ShaderResourceView** out_uv, bool* out_is_array);
  bool EnsureSharpShaders();
  HRESULT EnsureSharpTargets(uint32_t src_w, uint32_t src_h, uint32_t dst_w, uint32_t dst_h);
  HRESULT EnsureSharpNv12Target(uint32_t dst_w, uint32_t dst_h);
  HRESULT BlitVideo(const DecodedPicture& picture, uint32_t width, uint32_t height, const StreamColour& colour,
                    ID3D11Texture2D* target, uint32_t target_width, uint32_t target_height);
  HRESULT RunSharpPass(ID3D11Texture2D* target, uint32_t src_w, uint32_t src_h, uint32_t dst_w, uint32_t dst_h);
  HRESULT RunSharpNv12Pass(const DecodedPicture& picture, const D3D11_TEXTURE2D_DESC& src_desc, uint32_t width,
                           uint32_t height, const StreamColour& colour, ID3D11Texture2D* target, uint32_t dst_w,
                           uint32_t dst_h);

  Microsoft::WRL::ComPtr<ID3D11Device> device_;
  Microsoft::WRL::ComPtr<ID3D11DeviceContext> context_;
  Microsoft::WRL::ComPtr<ID3D11VideoDevice> video_device_;
  Microsoft::WRL::ComPtr<ID3D11VideoContext1> video_context_;
  Microsoft::WRL::ComPtr<ID3D11VideoProcessorEnumerator> enumerator_;
  Microsoft::WRL::ComPtr<ID3D11VideoProcessor> processor_;
  std::vector<InputViewEntry> input_views_;
  std::vector<Nv12SrvEntry> nv12_srvs_;
  std::vector<OutputViewEntry> output_views_;
  std::vector<TargetRtvEntry> target_rtvs_;
  uint32_t in_width_ = 0, in_height_ = 0, out_width_ = 0, out_height_ = 0;
  DXGI_COLOR_SPACE_TYPE vp_stream_color_space_ = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601;
  uint32_t vp_src_w_ = 0, vp_src_h_ = 0, vp_dst_w_ = 0, vp_dst_h_ = 0;
  bool vp_stream_state_valid_ = false;

  // D3D11 2-pass EASU + RCAS sharp upscaler (lazily compiled via d3dcompiler_47.dll).
  bool sharp_init_attempted_ = false;
  bool sharp_ready_ = false;
  bool sharp_nv12_ready_ = false;
  Microsoft::WRL::ComPtr<ID3D11VertexShader> sharp_vs_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> easu_ps_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> rcas_ps_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> easu_y_ps_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> easu_y_array_ps_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> rcas_nv12_ps_;
  Microsoft::WRL::ComPtr<ID3D11PixelShader> rcas_nv12_array_ps_;
  Microsoft::WRL::ComPtr<ID3D11SamplerState> uv_sampler_;
  Microsoft::WRL::ComPtr<ID3D11RasterizerState> sharp_rs_;
  Microsoft::WRL::ComPtr<ID3D11Buffer> easu_cb_;
  Microsoft::WRL::ComPtr<ID3D11Buffer> rcas_cb_;
  Microsoft::WRL::ComPtr<ID3D11Buffer> easu_y_cb_;
  Microsoft::WRL::ComPtr<ID3D11Buffer> rcas_nv12_cb_;
  EasuCbData cached_easu_cb_{};
  RcasCbData cached_rcas_cb_{};
  EasuYCbData cached_easu_y_cb_{};
  RcasNv12CbData cached_rcas_nv12_cb_{};
  bool easu_cb_valid_ = false;
  bool rcas_cb_valid_ = false;
  bool easu_y_cb_valid_ = false;
  bool rcas_nv12_cb_valid_ = false;
  Microsoft::WRL::ComPtr<ID3D11Texture2D> src_rgb_;
  Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> src_rgb_srv_;
  Microsoft::WRL::ComPtr<ID3D11Texture2D> easu_rt_;
  Microsoft::WRL::ComPtr<ID3D11RenderTargetView> easu_rtv_;
  Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> easu_srv_;
  Microsoft::WRL::ComPtr<ID3D11Texture2D> easu_y_rt_;
  Microsoft::WRL::ComPtr<ID3D11RenderTargetView> easu_y_rtv_;
  Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> easu_y_srv_;
  uint32_t sharp_src_w_ = 0, sharp_src_h_ = 0;
  uint32_t sharp_dst_w_ = 0, sharp_dst_h_ = 0;
  uint32_t sharp_y_dst_w_ = 0, sharp_y_dst_h_ = 0;
};

}  // namespace rdx_windows
