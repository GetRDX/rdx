// See video-processor.h.
#include "video-processor.h"

#include <d3dcommon.h>

#include <algorithm>
#include <cmath>
#include <cstring>
#include <utility>

using Microsoft::WRL::ComPtr;

namespace rdx_windows {

namespace {

using D3DCompileFn = HRESULT(WINAPI*)(LPCVOID, SIZE_T, LPCSTR, const D3D_SHADER_MACRO*, ID3DInclude*, LPCSTR, LPCSTR,
                                      UINT, UINT, ID3DBlob**, ID3DBlob**);

D3DCompileFn LoadD3DCompile() {
  static D3DCompileFn fn = []() -> D3DCompileFn {
    HMODULE mod = LoadLibraryExW(L"d3dcompiler_47.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!mod) return nullptr;
    return reinterpret_cast<D3DCompileFn>(GetProcAddress(mod, "D3DCompile"));
  }();
  return fn;
}

// 2-pass sharp upscaler: AMD FidelityFX Super Resolution 1 (EASU edge-adaptive lanczos upscale +
// RCAS contrast-adaptive sharpening), ported from the Apple Metal presenter (native/presenter/src/video.mm)
// to D3D11 HLSL SM 5.0 for crisp text on downscaled streams.
constexpr char kSharpHlsl[] = R"(
float4 fullscreen_vs(uint id : SV_VertexID) : SV_Position {
  float2 p = float2((id == 1) ? 3.0 : -1.0, (id == 2) ? -3.0 : 1.0);
  return float4(p, 0.0, 1.0);
}

cbuffer EasuParams : register(b0) {
  float2 u_ratio;
  int2 u_source_max;
};

Texture2D<float4> src_tex : register(t0);

float3 easu_read(int2 at) {
  return src_tex.Load(int3(clamp(at, int2(0, 0), u_source_max), 0)).rgb;
}

float luma_of(float3 rgb) {
  return dot(rgb, float3(0.2126, 0.7152, 0.0722));
}

void easu_set(inout float2 dir, inout float len, float weight, float a, float b, float c, float d, float e) {
  float run_x = max(abs(d - c), abs(c - b));
  float edge_x = d - b;
  dir.x += edge_x * weight;
  float sure_x = run_x > 0.0 ? saturate(abs(edge_x) / run_x) : 0.0;
  len += sure_x * sure_x * weight;
  float run_y = max(abs(e - c), abs(c - a));
  float edge_y = e - a;
  dir.y += edge_y * weight;
  float sure_y = run_y > 0.0 ? saturate(abs(edge_y) / run_y) : 0.0;
  len += sure_y * sure_y * weight;
}

void easu_tap(inout float3 sum, inout float total, float3 value, float2 offset, float2 dir, float2 stretch, float lobe,
              float clip) {
  float2 v = float2(offset.x * dir.x + offset.y * dir.y, -offset.x * dir.y + offset.y * dir.x) * stretch;
  float d2 = min(dot(v, v), clip);
  float w_b = 0.4 * d2 - 1.0;
  float w_a = lobe * d2 - 1.0;
  w_b *= w_b;
  w_a *= w_a;
  w_b = 1.5625 * w_b - 0.5625;
  float w = w_b * w_a;
  sum += value * w;
  total += w;
}

float4 easu_ps(float4 pos : SV_Position) : SV_Target {
  float2 p = pos.xy * u_ratio - 0.5;
  int2 f = int2(floor(p));
  float2 pp = p - float2(f);
  float3 b = easu_read(f + int2(0, -1)), c = easu_read(f + int2(1, -1));
  float3 e = easu_read(f + int2(-1, 0)), vf = easu_read(f);
  float3 g = easu_read(f + int2(1, 0)), h = easu_read(f + int2(2, 0));
  float3 i = easu_read(f + int2(-1, 1)), j = easu_read(f + int2(0, 1));
  float3 k = easu_read(f + int2(1, 1)), l = easu_read(f + int2(2, 1));
  float3 n = easu_read(f + int2(0, 2)), o = easu_read(f + int2(1, 2));

  float lb = luma_of(b), lc = luma_of(c), le = luma_of(e), lf = luma_of(vf);
  float lg = luma_of(g), lh = luma_of(h), li = luma_of(i), lj = luma_of(j);
  float lk = luma_of(k), ll = luma_of(l), ln = luma_of(n), lo = luma_of(o);

  float2 dir = float2(0.0, 0.0);
  float len = 0.0;
  easu_set(dir, len, (1.0 - pp.x) * (1.0 - pp.y), lb, le, lf, lg, lj);
  easu_set(dir, len, pp.x * (1.0 - pp.y), lc, lf, lg, lh, lk);
  easu_set(dir, len, (1.0 - pp.x) * pp.y, lf, li, lj, lk, ln);
  easu_set(dir, len, pp.x * pp.y, lg, lj, lk, ll, lo);

  float dir2 = dot(dir, dir);
  bool flat = dir2 < (1.0 / 32768.0);
  dir = flat ? float2(1.0, 0.0) : dir * rsqrt(dir2);
  len *= 0.5;
  len *= len;

  float stretch = dot(dir, dir) / max(abs(dir.x), abs(dir.y));
  float2 scale = float2(1.0 + (stretch - 1.0) * len, 1.0 - 0.5 * len);
  float lobe = 0.5 + len * ((0.25 - 0.04) - 0.5);
  float clip = 1.0 / lobe;

  float3 sum = float3(0.0, 0.0, 0.0);
  float total = 0.0;
  easu_tap(sum, total, b, float2(0.0, -1.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, c, float2(1.0, -1.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, e, float2(-1.0, 0.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, vf, float2(0.0, 0.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, g, float2(1.0, 0.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, h, float2(2.0, 0.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, i, float2(-1.0, 1.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, j, float2(0.0, 1.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, k, float2(1.0, 1.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, l, float2(2.0, 1.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, n, float2(0.0, 2.0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, o, float2(1.0, 2.0) - pp, dir, scale, lobe, clip);

  float3 low = min(min(vf, g), min(j, k));
  float3 high = max(max(vf, g), max(j, k));
  return float4(clamp(sum / total, low, high), 1.0);
}

cbuffer RcasParams : register(b0) {
  float u_attenuation;
  float u_pad;
  int2 u_enlarged_max;
};

Texture2D<float4> enlarged_tex : register(t0);

float3 rcas_read(int2 at) {
  return enlarged_tex.Load(int3(clamp(at, int2(0, 0), u_enlarged_max), 0)).rgb;
}

float4 rcas_ps(float4 pos : SV_Position) : SV_Target {
  int2 at = int2(pos.xy);
  float3 e = rcas_read(at);
  float3 b = rcas_read(at + int2(0, -1));
  float3 d = rcas_read(at + int2(-1, 0));
  float3 f = rcas_read(at + int2(1, 0));
  float3 h = rcas_read(at + int2(0, 1));
  float3 low = min(min(b, d), min(f, h));
  float3 high = max(max(b, d), max(f, h));
  float3 hit_low = min(low, e) / max(4.0 * high, 1.0 / 1024.0);
  float3 hit_high = (1.0 - max(high, e)) / min(4.0 * low - 4.0, -1.0 / 1024.0);
  float3 lobe_rgb = max(-0.1875, min(max(-hit_low, hit_high), 0.0));
  float lobe = max(lobe_rgb.r, max(lobe_rgb.g, lobe_rgb.b)) * u_attenuation;
  float3 sharpened = saturate((lobe * (b + d + f + h) + e) / (4.0 * lobe + 1.0));
  return float4(sharpened, 1.0);
}
)";

constexpr char kSharpNv12Hlsl[] = R"(
cbuffer EasuYParams : register(b0) {
  float2 u_y_ratio;
  int2 u_y_source_max;
  float u_y_black;
  float u_y_gain;
  float2 u_y_pad;
};

#ifdef USE_TEXTURE_ARRAY
Texture2DArray<float> src_y_tex : register(t0);
#else
Texture2D<float> src_y_tex : register(t0);
#endif

float easu_y_read(int2 at) {
#ifdef USE_TEXTURE_ARRAY
  float sample_y = src_y_tex.Load(int4(clamp(at, int2(0, 0), u_y_source_max), 0, 0));
#else
  float sample_y = src_y_tex.Load(int3(clamp(at, int2(0, 0), u_y_source_max), 0));
#endif
  return (sample_y - u_y_black) * u_y_gain;
}

void easu_y_set(inout float2 dir, inout float len, float weight, float a, float b, float c, float d, float e) {
  float run_x = max(abs(d - c), abs(c - b));
  float edge_x = d - b;
  dir.x += edge_x * weight;
  float sure_x = run_x > 0.0 ? saturate(abs(edge_x) / run_x) : 0.0;
  len += sure_x * sure_x * weight;
  float run_y = max(abs(e - c), abs(c - a));
  float edge_y = e - a;
  dir.y += edge_y * weight;
  float sure_y = run_y > 0.0 ? saturate(abs(edge_y) / run_y) : 0.0;
  len += sure_y * sure_y * weight;
}

void easu_y_tap(inout float sum, inout float total, float value, float2 offset, float2 dir, float2 stretch, float lobe,
                float clip_val) {
  float2 v = float2(offset.x * dir.x + offset.y * dir.y, -offset.x * dir.y + offset.y * dir.x) * stretch;
  float d2 = min(dot(v, v), clip_val);
  float w_b = 0.4 * d2 - 1.0;
  float w_a = lobe * d2 - 1.0;
  w_b *= w_b;
  w_a *= w_a;
  w_b = 1.5625 * w_b - 0.5625;
  float w = w_b * w_a;
  sum += value * w;
  total += w;
}

float4 easu_y_ps(float4 pos : SV_Position) : SV_Target {
  float2 p = pos.xy * u_y_ratio - 0.5;
  int2 f = int2(floor(p));
  float2 pp = p - float2(f);
  float b = easu_y_read(f + int2(0, -1)), c = easu_y_read(f + int2(1, -1));
  float e = easu_y_read(f + int2(-1, 0)), vf = easu_y_read(f);
  float g = easu_y_read(f + int2(1, 0)), h = easu_y_read(f + int2(2, 0));
  float i = easu_y_read(f + int2(-1, 1)), j = easu_y_read(f + int2(0, 1));
  float k = easu_y_read(f + int2(1, 1)), l = easu_y_read(f + int2(2, 1));
  float n = easu_y_read(f + int2(0, 2)), o = easu_y_read(f + int2(1, 2));

  float2 dir = float2(0.0, 0.0);
  float len = 0.0;
  easu_y_set(dir, len, (1.0 - pp.x) * (1.0 - pp.y), b, e, vf, g, j);
  easu_y_set(dir, len, pp.x * (1.0 - pp.y), c, vf, g, h, k);
  easu_y_set(dir, len, (1.0 - pp.x) * pp.y, vf, i, j, k, n);
  easu_y_set(dir, len, pp.x * pp.y, g, j, k, l, o);

  float dir2 = dot(dir, dir);
  bool flat = dir2 < (1.0 / 32768.0);
  dir = flat ? float2(1.0, 0.0) : dir * rsqrt(dir2);
  len *= 0.5;
  len *= len;

  float stretch = dot(dir, dir) / max(abs(dir.x), abs(dir.y));
  float2 scale = float2(1.0 + (stretch - 1.0) * len, 1.0 - 0.5 * len);
  float lobe = 0.5 + len * ((0.25 - 0.04) - 0.5);
  float clip_val = 1.0 / lobe;

  float sum = 0.0;
  float total = 0.0;
  easu_y_tap(sum, total, b, float2(0.0, -1.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, c, float2(1.0, -1.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, e, float2(-1.0, 0.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, vf, float2(0.0, 0.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, g, float2(1.0, 0.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, h, float2(2.0, 0.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, i, float2(-1.0, 1.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, j, float2(0.0, 1.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, k, float2(1.0, 1.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, l, float2(2.0, 1.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, n, float2(0.0, 2.0) - pp, dir, scale, lobe, clip_val);
  easu_y_tap(sum, total, o, float2(1.0, 2.0) - pp, dir, scale, lobe, clip_val);

  float low = min(min(vf, g), min(j, k));
  float high = max(max(vf, g), max(j, k));
  return float4(saturate(clamp(sum / total, low, high)), 0.0, 0.0, 1.0);
}

cbuffer RcasNv12Params : register(b0) {
  float2 u_r_cbcr;
  float2 u_g_cbcr;
  float2 u_b_cbcr;
  float u_cbcr_offset;
  float u_nv12_attenuation;
  float2 u_uv_scale;
  float2 u_uv_offset;
  float2 u_uv_min;
  float2 u_uv_max;
  int2 u_nv12_enlarged_max;
  int2 u_nv12_pad;
};

Texture2D<float> enlarged_y_tex : register(t0);
#ifdef USE_TEXTURE_ARRAY
Texture2DArray<float2> src_uv_tex : register(t1);
#else
Texture2D<float2> src_uv_tex : register(t1);
#endif
SamplerState uv_sampler : register(s0);

float rcas_y_read(int2 at) {
  return enlarged_y_tex.Load(int3(clamp(at, int2(0, 0), u_nv12_enlarged_max), 0));
}

float4 rcas_nv12_ps(float4 pos : SV_Position) : SV_Target {
  int2 at = int2(pos.xy);
  float e = rcas_y_read(at);
  float b = rcas_y_read(at + int2(0, -1));
  float d = rcas_y_read(at + int2(-1, 0));
  float f = rcas_y_read(at + int2(1, 0));
  float h = rcas_y_read(at + int2(0, 1));
  float low = min(min(b, d), min(f, h));
  float high = max(max(b, d), max(f, h));
  float hit_low = min(low, e) / max(4.0 * high, 1.0 / 1024.0);
  float hit_high = (1.0 - max(high, e)) / min(4.0 * low - 4.0, -1.0 / 1024.0);
  float lobe = max(-0.1875, min(max(-hit_low, hit_high), 0.0)) * u_nv12_attenuation;
  float y = saturate((lobe * (b + d + f + h) + e) / (4.0 * lobe + 1.0));
  float2 uv = clamp(pos.xy * u_uv_scale + u_uv_offset, u_uv_min, u_uv_max);
#ifdef USE_TEXTURE_ARRAY
  float2 cbcr = src_uv_tex.SampleLevel(uv_sampler, float3(uv, 0.0), 0.0) - u_cbcr_offset;
#else
  float2 cbcr = src_uv_tex.SampleLevel(uv_sampler, uv, 0.0) - u_cbcr_offset;
#endif
  float3 rgb = saturate(float3(
      y + dot(u_r_cbcr, cbcr),
      y + dot(u_g_cbcr, cbcr),
      y + dot(u_b_cbcr, cbcr)));
  return float4(rgb, 1.0);
}
)";

// RCAS sharpness 0.5 stops -> 2^-0.5 ≈ 0.7071 attenuation (matches Apple Metal text clarity).
constexpr float kRcasAttenuation = 0.70710678f;

}  // namespace

HRESULT VideoProcessor::Open(ID3D11Device* device, ID3D11DeviceContext* context) {
  Close();
  if (!device || !context) return E_POINTER;
  device_ = device;
  context_ = context;
  HRESULT hr = device->QueryInterface(IID_PPV_ARGS(&video_device_));
  if (SUCCEEDED(hr)) hr = context->QueryInterface(IID_PPV_ARGS(&video_context_));
  if (FAILED(hr)) Close();
  return hr;
}

void VideoProcessor::ClearInputViews() {
  input_views_.clear();
  nv12_srvs_.clear();
}

void VideoProcessor::ClearOutputViews() {
  output_views_.clear();
  target_rtvs_.clear();
}

void VideoProcessor::Close() {
  ClearInputViews();
  ClearOutputViews();
  src_rgb_srv_.Reset();
  src_rgb_.Reset();
  easu_srv_.Reset();
  easu_rtv_.Reset();
  easu_rt_.Reset();
  easu_y_srv_.Reset();
  easu_y_rtv_.Reset();
  easu_y_rt_.Reset();
  easu_cb_.Reset();
  rcas_cb_.Reset();
  easu_y_cb_.Reset();
  rcas_nv12_cb_.Reset();
  uv_sampler_.Reset();
  sharp_rs_.Reset();
  rcas_ps_.Reset();
  easu_ps_.Reset();
  rcas_nv12_array_ps_.Reset();
  rcas_nv12_ps_.Reset();
  easu_y_array_ps_.Reset();
  easu_y_ps_.Reset();
  sharp_vs_.Reset();
  sharp_init_attempted_ = false;
  sharp_ready_ = false;
  sharp_nv12_ready_ = false;
  easu_cb_valid_ = false;
  rcas_cb_valid_ = false;
  easu_y_cb_valid_ = false;
  rcas_nv12_cb_valid_ = false;
  sharp_src_w_ = sharp_src_h_ = sharp_dst_w_ = sharp_dst_h_ = 0;
  sharp_y_dst_w_ = sharp_y_dst_h_ = 0;
  processor_.Reset();
  enumerator_.Reset();
  video_context_.Reset();
  video_device_.Reset();
  context_.Reset();
  device_.Reset();
  in_width_ = in_height_ = out_width_ = out_height_ = 0;
  vp_src_w_ = vp_src_h_ = vp_dst_w_ = vp_dst_h_ = 0;
  vp_stream_state_valid_ = false;
}

bool VideoProcessor::EnsureSharpShaders() {
  static_assert(sizeof(EasuCbData) == 16, "EasuCbData must be 16-byte aligned");
  static_assert(sizeof(RcasCbData) == 16, "RcasCbData must be 16-byte aligned");
  static_assert(sizeof(EasuYCbData) == 32, "EasuYCbData must be 16-byte aligned");
  static_assert(sizeof(RcasNv12CbData) == 80, "RcasNv12CbData must be 16-byte aligned");

  if (sharp_init_attempted_) return sharp_ready_;
  sharp_init_attempted_ = true;
  if (!device_) return false;
  const D3DCompileFn compile = LoadD3DCompile();
  if (!compile) return false;

  const auto compile_stage = [&](const char* source, size_t source_len, const char* source_name,
                                 const D3D_SHADER_MACRO* defines, const char* entry, const char* target,
                                 ComPtr<ID3DBlob>& blob) -> bool {
    ComPtr<ID3DBlob> errors;
    return SUCCEEDED(compile(source, source_len, source_name, defines, nullptr, entry, target, 0, 0, &blob, &errors)) &&
           blob != nullptr;
  };

  ComPtr<ID3DBlob> vs_blob, easu_blob, rcas_blob;
  if (!compile_stage(kSharpHlsl, sizeof(kSharpHlsl) - 1, "rdx_sharp.hlsl", nullptr, "fullscreen_vs", "vs_5_0",
                     vs_blob) ||
      !compile_stage(kSharpHlsl, sizeof(kSharpHlsl) - 1, "rdx_sharp.hlsl", nullptr, "easu_ps", "ps_5_0", easu_blob) ||
      !compile_stage(kSharpHlsl, sizeof(kSharpHlsl) - 1, "rdx_sharp.hlsl", nullptr, "rcas_ps", "ps_5_0", rcas_blob)) {
    return false;
  }
  if (FAILED(device_->CreateVertexShader(vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &sharp_vs_)) ||
      FAILED(device_->CreatePixelShader(easu_blob->GetBufferPointer(), easu_blob->GetBufferSize(), nullptr, &easu_ps_)) ||
      FAILED(device_->CreatePixelShader(rcas_blob->GetBufferPointer(), rcas_blob->GetBufferSize(), nullptr, &rcas_ps_))) {
    return false;
  }

  D3D11_RASTERIZER_DESC rs{};
  rs.FillMode = D3D11_FILL_SOLID;
  rs.CullMode = D3D11_CULL_NONE;
  rs.DepthClipEnable = FALSE;
  if (FAILED(device_->CreateRasterizerState(&rs, &sharp_rs_))) return false;

  D3D11_BUFFER_DESC cb{};
  cb.ByteWidth = sizeof(EasuCbData);
  cb.Usage = D3D11_USAGE_DEFAULT;
  cb.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
  if (FAILED(device_->CreateBuffer(&cb, nullptr, &easu_cb_))) return false;
  cb.ByteWidth = sizeof(RcasCbData);
  if (FAILED(device_->CreateBuffer(&cb, nullptr, &rcas_cb_))) return false;

  sharp_ready_ = true;

  const D3D_SHADER_MACRO array_macros[] = {{"USE_TEXTURE_ARRAY", "1"}, {nullptr, nullptr}};
  ComPtr<ID3DBlob> easu_y_blob, easu_y_array_blob, rcas_nv12_blob, rcas_nv12_array_blob;
  if (compile_stage(kSharpNv12Hlsl, sizeof(kSharpNv12Hlsl) - 1, "rdx_sharp_nv12.hlsl", nullptr, "easu_y_ps", "ps_5_0",
                    easu_y_blob) &&
      compile_stage(kSharpNv12Hlsl, sizeof(kSharpNv12Hlsl) - 1, "rdx_sharp_nv12.hlsl", array_macros, "easu_y_ps",
                    "ps_5_0", easu_y_array_blob) &&
      compile_stage(kSharpNv12Hlsl, sizeof(kSharpNv12Hlsl) - 1, "rdx_sharp_nv12.hlsl", nullptr, "rcas_nv12_ps",
                    "ps_5_0", rcas_nv12_blob) &&
      compile_stage(kSharpNv12Hlsl, sizeof(kSharpNv12Hlsl) - 1, "rdx_sharp_nv12.hlsl", array_macros, "rcas_nv12_ps",
                    "ps_5_0", rcas_nv12_array_blob)) {
    D3D11_SAMPLER_DESC samp{};
    samp.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    samp.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
    samp.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
    samp.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
    samp.MaxAnisotropy = 1;
    samp.ComparisonFunc = D3D11_COMPARISON_NEVER;
    samp.MinLOD = 0.0f;
    samp.MaxLOD = D3D11_FLOAT32_MAX;

    D3D11_BUFFER_DESC y_cb{};
    y_cb.ByteWidth = sizeof(EasuYCbData);
    y_cb.Usage = D3D11_USAGE_DEFAULT;
    y_cb.BindFlags = D3D11_BIND_CONSTANT_BUFFER;

    D3D11_BUFFER_DESC nv12_cb{};
    nv12_cb.ByteWidth = sizeof(RcasNv12CbData);
    nv12_cb.Usage = D3D11_USAGE_DEFAULT;
    nv12_cb.BindFlags = D3D11_BIND_CONSTANT_BUFFER;

    if (SUCCEEDED(device_->CreatePixelShader(easu_y_blob->GetBufferPointer(), easu_y_blob->GetBufferSize(), nullptr,
                                             &easu_y_ps_)) &&
        SUCCEEDED(device_->CreatePixelShader(easu_y_array_blob->GetBufferPointer(), easu_y_array_blob->GetBufferSize(),
                                             nullptr, &easu_y_array_ps_)) &&
        SUCCEEDED(device_->CreatePixelShader(rcas_nv12_blob->GetBufferPointer(), rcas_nv12_blob->GetBufferSize(),
                                             nullptr, &rcas_nv12_ps_)) &&
        SUCCEEDED(device_->CreatePixelShader(rcas_nv12_array_blob->GetBufferPointer(),
                                             rcas_nv12_array_blob->GetBufferSize(), nullptr, &rcas_nv12_array_ps_)) &&
        SUCCEEDED(device_->CreateSamplerState(&samp, &uv_sampler_)) &&
        SUCCEEDED(device_->CreateBuffer(&y_cb, nullptr, &easu_y_cb_)) &&
        SUCCEEDED(device_->CreateBuffer(&nv12_cb, nullptr, &rcas_nv12_cb_))) {
      sharp_nv12_ready_ = true;
    } else {
      easu_y_ps_.Reset();
      easu_y_array_ps_.Reset();
      rcas_nv12_ps_.Reset();
      rcas_nv12_array_ps_.Reset();
      uv_sampler_.Reset();
      easu_y_cb_.Reset();
      rcas_nv12_cb_.Reset();
    }
  }

  return true;
}

HRESULT VideoProcessor::EnsureSharpTargets(uint32_t src_w, uint32_t src_h, uint32_t dst_w, uint32_t dst_h) {
  if (!src_rgb_ || sharp_src_w_ != src_w || sharp_src_h_ != src_h) {
    src_rgb_srv_.Reset();
    src_rgb_.Reset();
    // Drop VP output view referencing old src_rgb_.
    ClearOutputViews();
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = src_w;
    desc.Height = src_h;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    HRESULT hr = device_->CreateTexture2D(&desc, nullptr, &src_rgb_);
    if (SUCCEEDED(hr)) hr = device_->CreateShaderResourceView(src_rgb_.Get(), nullptr, &src_rgb_srv_);
    if (FAILED(hr)) {
      src_rgb_srv_.Reset();
      src_rgb_.Reset();
      sharp_src_w_ = sharp_src_h_ = 0;
      return hr;
    }
    sharp_src_w_ = src_w;
    sharp_src_h_ = src_h;
  }
  if (!easu_rt_ || sharp_dst_w_ != dst_w || sharp_dst_h_ != dst_h) {
    easu_srv_.Reset();
    easu_rtv_.Reset();
    easu_rt_.Reset();
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = dst_w;
    desc.Height = dst_h;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    HRESULT hr = device_->CreateTexture2D(&desc, nullptr, &easu_rt_);
    if (SUCCEEDED(hr)) hr = device_->CreateRenderTargetView(easu_rt_.Get(), nullptr, &easu_rtv_);
    if (SUCCEEDED(hr)) hr = device_->CreateShaderResourceView(easu_rt_.Get(), nullptr, &easu_srv_);
    if (FAILED(hr)) {
      easu_srv_.Reset();
      easu_rtv_.Reset();
      easu_rt_.Reset();
      sharp_dst_w_ = sharp_dst_h_ = 0;
      return hr;
    }
    sharp_dst_w_ = dst_w;
    sharp_dst_h_ = dst_h;
  }
  return S_OK;
}

HRESULT VideoProcessor::EnsureSharpNv12Target(uint32_t dst_w, uint32_t dst_h) {
  if (easu_y_rt_ && sharp_y_dst_w_ == dst_w && sharp_y_dst_h_ == dst_h) return S_OK;
  easu_y_srv_.Reset();
  easu_y_rtv_.Reset();
  easu_y_rt_.Reset();
  D3D11_TEXTURE2D_DESC desc{};
  desc.Width = dst_w;
  desc.Height = dst_h;
  desc.MipLevels = 1;
  desc.ArraySize = 1;
  desc.Format = DXGI_FORMAT_R8_UNORM;
  desc.SampleDesc.Count = 1;
  desc.Usage = D3D11_USAGE_DEFAULT;
  desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
  HRESULT hr = device_->CreateTexture2D(&desc, nullptr, &easu_y_rt_);
  if (SUCCEEDED(hr)) hr = device_->CreateRenderTargetView(easu_y_rt_.Get(), nullptr, &easu_y_rtv_);
  if (SUCCEEDED(hr)) hr = device_->CreateShaderResourceView(easu_y_rt_.Get(), nullptr, &easu_y_srv_);
  if (FAILED(hr)) {
    easu_y_srv_.Reset();
    easu_y_rtv_.Reset();
    easu_y_rt_.Reset();
    sharp_y_dst_w_ = sharp_y_dst_h_ = 0;
    return hr;
  }
  sharp_y_dst_w_ = dst_w;
  sharp_y_dst_h_ = dst_h;
  return S_OK;
}

HRESULT VideoProcessor::GetNv12Srvs(ID3D11Texture2D* texture, UINT subresource, const D3D11_TEXTURE2D_DESC& desc,
                                    ID3D11ShaderResourceView** out_y, ID3D11ShaderResourceView** out_uv,
                                    bool* out_is_array) {
  for (auto it = nv12_srvs_.begin(); it != nv12_srvs_.end(); ++it) {
    if (it->texture == texture && it->subresource == subresource) {
      if (it + 1 != nv12_srvs_.end()) std::rotate(it, it + 1, nv12_srvs_.end());
      *out_y = nv12_srvs_.back().y_srv.Get();
      *out_uv = nv12_srvs_.back().uv_srv.Get();
      *out_is_array = nv12_srvs_.back().is_array;
      return S_OK;
    }
  }
  const bool is_array = desc.ArraySize > 1;
  D3D11_SHADER_RESOURCE_VIEW_DESC y_desc{};
  D3D11_SHADER_RESOURCE_VIEW_DESC uv_desc{};
  y_desc.Format = DXGI_FORMAT_R8_UNORM;
  uv_desc.Format = DXGI_FORMAT_R8G8_UNORM;
  if (is_array) {
    y_desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
    y_desc.Texture2DArray.MostDetailedMip = 0;
    y_desc.Texture2DArray.MipLevels = 1;
    y_desc.Texture2DArray.FirstArraySlice = subresource;
    y_desc.Texture2DArray.ArraySize = 1;
    uv_desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
    uv_desc.Texture2DArray.MostDetailedMip = 0;
    uv_desc.Texture2DArray.MipLevels = 1;
    uv_desc.Texture2DArray.FirstArraySlice = subresource;
    uv_desc.Texture2DArray.ArraySize = 1;
  } else {
    y_desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    y_desc.Texture2D.MostDetailedMip = 0;
    y_desc.Texture2D.MipLevels = 1;
    uv_desc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    uv_desc.Texture2D.MostDetailedMip = 0;
    uv_desc.Texture2D.MipLevels = 1;
  }
  ComPtr<ID3D11ShaderResourceView> y_srv;
  ComPtr<ID3D11ShaderResourceView> uv_srv;
  HRESULT hr = device_->CreateShaderResourceView(texture, &y_desc, &y_srv);
  if (SUCCEEDED(hr)) hr = device_->CreateShaderResourceView(texture, &uv_desc, &uv_srv);
  if (FAILED(hr)) return hr;
  if (nv12_srvs_.size() >= kMaxInputViews) nv12_srvs_.erase(nv12_srvs_.begin());
  nv12_srvs_.push_back(Nv12SrvEntry{texture, subresource, is_array, std::move(y_srv), std::move(uv_srv)});
  *out_y = nv12_srvs_.back().y_srv.Get();
  *out_uv = nv12_srvs_.back().uv_srv.Get();
  *out_is_array = is_array;
  return S_OK;
}

HRESULT VideoProcessor::GetTargetRtv(ID3D11Texture2D* target, ID3D11RenderTargetView** out) {
  for (auto it = target_rtvs_.begin(); it != target_rtvs_.end(); ++it) {
    if (it->texture == target) {
      if (it + 1 != target_rtvs_.end()) std::rotate(it, it + 1, target_rtvs_.end());
      *out = target_rtvs_.back().rtv.Get();
      return S_OK;
    }
  }
  ComPtr<ID3D11RenderTargetView> rtv;
  const HRESULT hr = device_->CreateRenderTargetView(target, nullptr, &rtv);
  if (FAILED(hr)) return hr;
  if (target_rtvs_.size() >= kMaxOutputViews) target_rtvs_.erase(target_rtvs_.begin());
  target_rtvs_.push_back(TargetRtvEntry{target, std::move(rtv)});
  *out = target_rtvs_.back().rtv.Get();
  return S_OK;
}

HRESULT VideoProcessor::RunSharpPass(ID3D11Texture2D* target, uint32_t src_w, uint32_t src_h, uint32_t dst_w,
                                     uint32_t dst_h) {
  ID3D11RenderTargetView* target_rtv = nullptr;
  const HRESULT hr = GetTargetRtv(target, &target_rtv);
  if (FAILED(hr)) return hr;

  D3D11_VIEWPORT vp{};
  vp.Width = static_cast<float>(dst_w);
  vp.Height = static_cast<float>(dst_h);
  vp.MaxDepth = 1.0f;

  context_->IASetInputLayout(nullptr);
  context_->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  context_->RSSetState(sharp_rs_.Get());
  context_->RSSetViewports(1, &vp);
  context_->OMSetBlendState(nullptr, nullptr, 0xffffffffu);
  context_->OMSetDepthStencilState(nullptr, 0);
  context_->VSSetShader(sharp_vs_.Get(), nullptr, 0);

  // Pass 1: EASU edge-adaptive lanczos upscale (src_rgb_ -> easu_rt_).
  const EasuCbData easu_data{
      static_cast<float>(src_w) / static_cast<float>(dst_w),
      static_cast<float>(src_h) / static_cast<float>(dst_h),
      static_cast<int32_t>(src_w) - 1,
      static_cast<int32_t>(src_h) - 1,
  };
  if (!easu_cb_valid_ || std::memcmp(&cached_easu_cb_, &easu_data, sizeof(easu_data)) != 0) {
    context_->UpdateSubresource(easu_cb_.Get(), 0, nullptr, &easu_data, 0, 0);
    cached_easu_cb_ = easu_data;
    easu_cb_valid_ = true;
  }
  ID3D11RenderTargetView* pass1_rtv = easu_rtv_.Get();
  ID3D11ShaderResourceView* pass1_srv = src_rgb_srv_.Get();
  ID3D11Buffer* pass1_cb = easu_cb_.Get();
  context_->OMSetRenderTargets(1, &pass1_rtv, nullptr);
  context_->PSSetShader(easu_ps_.Get(), nullptr, 0);
  context_->PSSetConstantBuffers(0, 1, &pass1_cb);
  context_->PSSetShaderResources(0, 1, &pass1_srv);
  context_->Draw(3, 0);

  // Unbind pass 1 RTV before binding easu_srv_ as SRV for pass 2.
  ID3D11ShaderResourceView* null_srv = nullptr;
  ID3D11RenderTargetView* null_rtv = nullptr;
  context_->PSSetShaderResources(0, 1, &null_srv);
  context_->OMSetRenderTargets(1, &null_rtv, nullptr);

  // Pass 2: RCAS contrast-adaptive sharpen (easu_rt_ -> target back buffer).
  const RcasCbData rcas_data{
      kRcasAttenuation,
      0.0f,
      static_cast<int32_t>(dst_w) - 1,
      static_cast<int32_t>(dst_h) - 1,
  };
  if (!rcas_cb_valid_ || std::memcmp(&cached_rcas_cb_, &rcas_data, sizeof(rcas_data)) != 0) {
    context_->UpdateSubresource(rcas_cb_.Get(), 0, nullptr, &rcas_data, 0, 0);
    cached_rcas_cb_ = rcas_data;
    rcas_cb_valid_ = true;
  }
  ID3D11ShaderResourceView* pass2_srv = easu_srv_.Get();
  ID3D11Buffer* pass2_cb = rcas_cb_.Get();
  context_->OMSetRenderTargets(1, &target_rtv, nullptr);
  context_->PSSetShader(rcas_ps_.Get(), nullptr, 0);
  context_->PSSetConstantBuffers(0, 1, &pass2_cb);
  context_->PSSetShaderResources(0, 1, &pass2_srv);
  context_->Draw(3, 0);

  // Clear bindings so swap-chain ResizeBuffers never sees a lingering back-buffer reference.
  context_->PSSetShaderResources(0, 1, &null_srv);
  context_->OMSetRenderTargets(1, &null_rtv, nullptr);
  return S_OK;
}

HRESULT VideoProcessor::RunSharpNv12Pass(const DecodedPicture& picture, const D3D11_TEXTURE2D_DESC& src_desc,
                                         uint32_t width, uint32_t height, const StreamColour& colour,
                                         ID3D11Texture2D* target, uint32_t dst_w, uint32_t dst_h) {
  HRESULT hr = EnsureSharpNv12Target(dst_w, dst_h);
  if (FAILED(hr)) return hr;

  ID3D11ShaderResourceView* y_srv = nullptr;
  ID3D11ShaderResourceView* uv_srv = nullptr;
  bool is_array = false;
  hr = GetNv12Srvs(picture.texture.Get(), picture.subresource, src_desc, &y_srv, &uv_srv, &is_array);
  if (FAILED(hr)) return hr;

  ID3D11RenderTargetView* target_rtv = nullptr;
  hr = GetTargetRtv(target, &target_rtv);
  if (FAILED(hr)) return hr;

  D3D11_VIEWPORT vp{};
  vp.Width = static_cast<float>(dst_w);
  vp.Height = static_cast<float>(dst_h);
  vp.MaxDepth = 1.0f;

  context_->IASetInputLayout(nullptr);
  context_->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
  context_->RSSetState(sharp_rs_.Get());
  context_->RSSetViewports(1, &vp);
  context_->OMSetBlendState(nullptr, nullptr, 0xffffffffu);
  context_->OMSetDepthStencilState(nullptr, 0);
  context_->VSSetShader(sharp_vs_.Get(), nullptr, 0);

  const EasuYCbData easu_y_data{
      static_cast<float>(width) / static_cast<float>(dst_w),
      static_cast<float>(height) / static_cast<float>(dst_h),
      static_cast<int32_t>(width) - 1,
      static_cast<int32_t>(height) - 1,
      colour.full_range ? 0.0f : static_cast<float>(16.0 / 255.0),
      colour.full_range ? 1.0f : static_cast<float>(255.0 / 219.0),
      0.0f,
      0.0f,
  };
  if (!easu_y_cb_valid_ || std::memcmp(&cached_easu_y_cb_, &easu_y_data, sizeof(easu_y_data)) != 0) {
    context_->UpdateSubresource(easu_y_cb_.Get(), 0, nullptr, &easu_y_data, 0, 0);
    cached_easu_y_cb_ = easu_y_data;
    easu_y_cb_valid_ = true;
  }

  ID3D11RenderTargetView* pass1_rtv = easu_y_rtv_.Get();
  ID3D11Buffer* pass1_cb = easu_y_cb_.Get();
  context_->OMSetRenderTargets(1, &pass1_rtv, nullptr);
  context_->PSSetShader(is_array ? easu_y_array_ps_.Get() : easu_y_ps_.Get(), nullptr, 0);
  context_->PSSetConstantBuffers(0, 1, &pass1_cb);
  context_->PSSetShaderResources(0, 1, &y_srv);
  context_->Draw(3, 0);

  ID3D11ShaderResourceView* null_srvs[2] = {nullptr, nullptr};
  ID3D11RenderTargetView* null_rtv = nullptr;
  context_->PSSetShaderResources(0, 1, null_srvs);
  context_->OMSetRenderTargets(1, &null_rtv, nullptr);

  const double kr = colour.bt709 ? 0.2126 : 0.299;
  const double kb = colour.bt709 ? 0.0722 : 0.114;
  const double kg = 1.0 - kr - kb;
  const double c_scale = colour.full_range ? 1.0 : (255.0 / 224.0);
  const float tex_w = static_cast<float>(src_desc.Width);
  const float tex_h = static_cast<float>(src_desc.Height);
  const uint32_t chroma_w = std::min<uint32_t>((width + 1u) / 2u, src_desc.Width / 2u);
  const uint32_t chroma_h = std::min<uint32_t>((height + 1u) / 2u, src_desc.Height / 2u);

  const RcasNv12CbData rcas_nv12_data{
      0.0f,
      static_cast<float>(c_scale * 2.0 * (1.0 - kr)),
      static_cast<float>(-c_scale * 2.0 * kb * (1.0 - kb) / kg),
      static_cast<float>(-c_scale * 2.0 * kr * (1.0 - kr) / kg),
      static_cast<float>(c_scale * 2.0 * (1.0 - kb)),
      0.0f,
      static_cast<float>(128.0 / 255.0),
      kRcasAttenuation,
      static_cast<float>(width) / (static_cast<float>(dst_w) * tex_w),
      static_cast<float>(height) / (static_cast<float>(dst_h) * tex_h),
      0.5f / tex_w,
      0.0f,
      1.0f / tex_w,
      1.0f / tex_h,
      static_cast<float>(2u * chroma_w - 1u) / tex_w,
      static_cast<float>(2u * chroma_h - 1u) / tex_h,
      static_cast<int32_t>(dst_w) - 1,
      static_cast<int32_t>(dst_h) - 1,
      0,
      0,
  };
  if (!rcas_nv12_cb_valid_ || std::memcmp(&cached_rcas_nv12_cb_, &rcas_nv12_data, sizeof(rcas_nv12_data)) != 0) {
    context_->UpdateSubresource(rcas_nv12_cb_.Get(), 0, nullptr, &rcas_nv12_data, 0, 0);
    cached_rcas_nv12_cb_ = rcas_nv12_data;
    rcas_nv12_cb_valid_ = true;
  }

  ID3D11ShaderResourceView* pass2_srvs[2] = {easu_y_srv_.Get(), uv_srv};
  ID3D11SamplerState* pass2_sampler = uv_sampler_.Get();
  ID3D11Buffer* pass2_cb = rcas_nv12_cb_.Get();
  context_->OMSetRenderTargets(1, &target_rtv, nullptr);
  context_->PSSetShader(is_array ? rcas_nv12_array_ps_.Get() : rcas_nv12_ps_.Get(), nullptr, 0);
  context_->PSSetConstantBuffers(0, 1, &pass2_cb);
  context_->PSSetShaderResources(0, 2, pass2_srvs);
  context_->PSSetSamplers(0, 1, &pass2_sampler);
  context_->Draw(3, 0);

  ID3D11SamplerState* null_sampler = nullptr;
  context_->PSSetShaderResources(0, 2, null_srvs);
  context_->PSSetSamplers(0, 1, &null_sampler);
  context_->OMSetRenderTargets(1, &null_rtv, nullptr);
  return S_OK;
}

HRESULT VideoProcessor::Ensure(uint32_t width, uint32_t height, uint32_t out_width, uint32_t out_height) {
  if (processor_ && in_width_ == width && in_height_ == height && out_width_ == out_width && out_height_ == out_height)
    return S_OK;
  ClearInputViews();
  output_views_.clear();
  processor_.Reset();
  enumerator_.Reset();
  vp_stream_state_valid_ = false;
  D3D11_VIDEO_PROCESSOR_CONTENT_DESC content{};
  content.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
  content.InputWidth = width;
  content.InputHeight = height;
  content.OutputWidth = out_width;
  content.OutputHeight = out_height;
  content.Usage = D3D11_VIDEO_USAGE_OPTIMAL_SPEED;
  HRESULT hr = video_device_->CreateVideoProcessorEnumerator(&content, &enumerator_);
  if (SUCCEEDED(hr)) hr = video_device_->CreateVideoProcessor(enumerator_.Get(), 0, &processor_);
  if (FAILED(hr)) return hr;
  in_width_ = width;
  in_height_ = height;
  out_width_ = out_width;
  out_height_ = out_height;
  // No sharpening, denoising or other automatic processing: text must stay as encoded.
  video_context_->VideoProcessorSetStreamAutoProcessingMode(processor_.Get(), 0, FALSE);
  video_context_->VideoProcessorSetStreamFrameFormat(processor_.Get(), 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
  video_context_->VideoProcessorSetOutputColorSpace1(processor_.Get(), DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
  video_context_->VideoProcessorSetOutputAlphaFillMode(processor_.Get(), D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE, 0);
  return S_OK;
}

HRESULT VideoProcessor::GetInputView(ID3D11Texture2D* texture, UINT subresource, ID3D11VideoProcessorInputView** out) {
  for (auto it = input_views_.begin(); it != input_views_.end(); ++it) {
    if (it->texture == texture && it->subresource == subresource) {
      if (it + 1 != input_views_.end()) std::rotate(it, it + 1, input_views_.end());
      *out = input_views_.back().view.Get();
      return S_OK;
    }
  }
  D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC input_desc{};
  input_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
  input_desc.Texture2D.ArraySlice = subresource;
  ComPtr<ID3D11VideoProcessorInputView> input;
  const HRESULT hr = video_device_->CreateVideoProcessorInputView(texture, enumerator_.Get(), &input_desc, &input);
  if (FAILED(hr)) return hr;
  if (input_views_.size() >= kMaxInputViews) input_views_.erase(input_views_.begin());
  input_views_.push_back(InputViewEntry{texture, subresource, std::move(input)});
  *out = input_views_.back().view.Get();
  return S_OK;
}

HRESULT VideoProcessor::GetOutputView(ID3D11Texture2D* target, ID3D11VideoProcessorOutputView** out) {
  for (auto it = output_views_.begin(); it != output_views_.end(); ++it) {
    if (it->texture == target) {
      if (it + 1 != output_views_.end()) std::rotate(it, it + 1, output_views_.end());
      *out = output_views_.back().view.Get();
      return S_OK;
    }
  }
  D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC output_desc{};
  output_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
  ComPtr<ID3D11VideoProcessorOutputView> output;
  const HRESULT hr = video_device_->CreateVideoProcessorOutputView(target, enumerator_.Get(), &output_desc, &output);
  if (FAILED(hr)) return hr;
  if (output_views_.size() >= kMaxOutputViews) output_views_.erase(output_views_.begin());
  output_views_.push_back(OutputViewEntry{target, std::move(output)});
  *out = output_views_.back().view.Get();
  return S_OK;
}

HRESULT VideoProcessor::BlitVideo(const DecodedPicture& picture, uint32_t width, uint32_t height,
                                  const StreamColour& colour, ID3D11Texture2D* target, uint32_t target_width,
                                  uint32_t target_height) {
  HRESULT hr = Ensure(width, height, target_width, target_height);
  if (FAILED(hr)) return hr;
  ID3D11VideoProcessorInputView* input = nullptr;
  if (FAILED(hr = GetInputView(picture.texture.Get(), picture.subresource, &input))) return hr;
  ID3D11VideoProcessorOutputView* output = nullptr;
  if (FAILED(hr = GetOutputView(target, &output))) return hr;
  const DXGI_COLOR_SPACE_TYPE color_space =
      colour.bt709 ? (colour.full_range ? DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                                        : DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709)
                   : (colour.full_range ? DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601
                                        : DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601);
  if (!vp_stream_state_valid_ || vp_stream_color_space_ != color_space) {
    video_context_->VideoProcessorSetStreamColorSpace1(processor_.Get(), 0, color_space);
    vp_stream_color_space_ = color_space;
  }
  if (!vp_stream_state_valid_ || vp_src_w_ != width || vp_src_h_ != height) {
    const RECT source{0, 0, static_cast<LONG>(width), static_cast<LONG>(height)};
    video_context_->VideoProcessorSetStreamSourceRect(processor_.Get(), 0, TRUE, &source);
    vp_src_w_ = width;
    vp_src_h_ = height;
  }
  if (!vp_stream_state_valid_ || vp_dst_w_ != target_width || vp_dst_h_ != target_height) {
    const RECT whole{0, 0, static_cast<LONG>(target_width), static_cast<LONG>(target_height)};
    video_context_->VideoProcessorSetStreamDestRect(processor_.Get(), 0, TRUE, &whole);
    video_context_->VideoProcessorSetOutputTargetRect(processor_.Get(), TRUE, &whole);
    vp_dst_w_ = target_width;
    vp_dst_h_ = target_height;
  }
  vp_stream_state_valid_ = true;
  D3D11_VIDEO_PROCESSOR_STREAM stream{};
  stream.Enable = TRUE;
  stream.pInputSurface = input;
  return video_context_->VideoProcessorBlt(processor_.Get(), output, 0, 1, &stream);
}

HRESULT VideoProcessor::Convert(const DecodedPicture& picture, uint32_t width, uint32_t height, const StreamColour& colour,
                                ID3D11Texture2D* target) {
  if (!video_device_ || !target || !picture.texture) return E_UNEXPECTED;
  D3D11_TEXTURE2D_DESC target_desc{};
  target->GetDesc(&target_desc);
  // Use 2-pass D3D11 EASU + RCAS when upscaling to a larger swap-chain target; fall back cleanly
  // to VideoProcessorBlt when 1:1, downscaling, or if d3dcompiler_47.dll is unavailable.
  if ((target_desc.Width > width || target_desc.Height > height) && EnsureSharpShaders()) {
    if (sharp_nv12_ready_) {
      D3D11_TEXTURE2D_DESC src_desc{};
      picture.texture->GetDesc(&src_desc);
      if (src_desc.Format == DXGI_FORMAT_NV12 && (src_desc.BindFlags & D3D11_BIND_SHADER_RESOURCE) != 0 &&
          src_desc.MipLevels == 1 && picture.subresource < src_desc.ArraySize && src_desc.Width >= 2 &&
          src_desc.Height >= 2 && (src_desc.Width & 1u) == 0 && (src_desc.Height & 1u) == 0 && width >= 2 &&
          height >= 2 && width <= src_desc.Width && height <= src_desc.Height) {
        if (SUCCEEDED(RunSharpNv12Pass(picture, src_desc, width, height, colour, target, target_desc.Width,
                                       target_desc.Height))) {
          return S_OK;
        }
      }
    }
    if (SUCCEEDED(EnsureSharpTargets(width, height, target_desc.Width, target_desc.Height))) {
      HRESULT hr = BlitVideo(picture, width, height, colour, src_rgb_.Get(), width, height);
      if (SUCCEEDED(hr)) hr = RunSharpPass(target, width, height, target_desc.Width, target_desc.Height);
      if (SUCCEEDED(hr)) return S_OK;
    }
  }
  return BlitVideo(picture, width, height, colour, target, target_desc.Width, target_desc.Height);
}

}  // namespace rdx_windows
