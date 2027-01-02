// The presenter library's portable video pieces (video.h): the probe's luma sample, Y'CbCr conversion and the Metal
// shader, the layer stack, and one VideoToolbox session. Frame bytes are untrusted: every structure was parsed by the
// bounds-checked code in h264-parse.h before it gets here.
#import "video.h"

#include <TargetConditionals.h>
#include <os/lock.h>

#include <atomic>
#include <cstring>
#include <memory>

#include "hevc-parse.h"

namespace {

using rdx_present::DrawableSize;
using rdx_present::Layout;
using rdx_present::PixelSize;

// Biplanar Y'CbCr FourCCs spelled explicitly so newer 4:4:4 / 10-bit constants compile across all Apple SDKs
// without -Wfour-char-constants warnings:
//   8-bit  4:2:0: '420v' (video), '420f' (full)
//   8-bit  4:4:4: '444v' (video), '444f' (full)
//   10-bit 4:2:0: 'x420' (video), 'xf20' (full)
//   10-bit 4:4:4: 'x444' (video), 'xf44' (full)
constexpr OSType kFmt420v = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
constexpr OSType kFmt420f = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
constexpr OSType kFmt444v = 0x34343476u;  // '444v'
constexpr OSType kFmt444f = 0x34343466u;  // '444f'
constexpr OSType kFmtX420 = kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
constexpr OSType kFmtXf20 = kCVPixelFormatType_420YpCbCr10BiPlanarFullRange;
constexpr OSType kFmtX444 = 0x78343434u;  // 'x444'
constexpr OSType kFmtXf44 = 0x78663434u;  // 'xf44'

// The decoder's output: biplanar Y'CbCr (4:2:0 or 4:4:4, 8-bit or 10-bit), in the range the stream declares.
// Converting to RGB in the fragment shader instead of in VideoToolbox makes decoding cheaper and preserves
// exact 1:1 4:4:4 chroma without intermediate color-space conversion.
bool IsFullRange(OSType format) {
  return format == kFmt420f || format == kFmt444f || format == kFmtXf20 || format == kFmtXf44;
}
bool Is444(OSType format) {
  return format == kFmt444v || format == kFmt444f || format == kFmtX444 || format == kFmtXf44;
}
bool Is10Bit(OSType format) {
  return format == kFmtX420 || format == kFmtXf20 || format == kFmtX444 || format == kFmtXf44;
}
bool IsBiPlanarYCbCr(OSType format) {
  return format == kFmt420v || format == kFmt420f || format == kFmt444v || format == kFmt444f ||
         format == kFmtX420 || format == kFmtXf20 || format == kFmtX444 || format == kFmtXf44;
}

uint16_t ReadU16Unaligned(const uint8_t* ptr) {
  uint16_t value = 0;
  std::memcpy(&value, ptr, sizeof(value));
  return value;
}

}  // namespace

namespace rdx_present {

// Mean luma of the probe rect, from the frame's Y plane as a full-range 0-255 value, or NaN.
double LumaOf(CVPixelBufferRef buffer, const ProbeRect& probe) {
  const OSType format = CVPixelBufferGetPixelFormatType(buffer);
  if (!probe.set || !IsBiPlanarYCbCr(format)) return NAN;
  if (CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return NAN;
  const size_t width = CVPixelBufferGetWidthOfPlane(buffer, 0), height = CVPixelBufferGetHeightOfPlane(buffer, 0);
  const size_t stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0);
  const uint8_t* base = static_cast<const uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(buffer, 0));
  const bool tenBit = Is10Bit(format);
  const size_t minStride = width * (tenBit ? 2u : 1u);
  double sum = 0;
  int count = 0;
  constexpr int kSamples = 16;
  for (int j = 0; base && width && height && stride >= minStride && j < kSamples; ++j) {
    const double v = probe.y0 + (probe.y1 - probe.y0) * (j + 0.5) / kSamples;
    const size_t y = std::min(height - 1, static_cast<size_t>(v * height));
    for (int i = 0; i < kSamples; ++i) {
      const double u = probe.x0 + (probe.x1 - probe.x0) * (i + 0.5) / kSamples;
      const size_t x = std::min(width - 1, static_cast<size_t>(u * width));
      if (tenBit) {
        const uint16_t sample = ReadU16Unaligned(base + y * stride + x * 2);
        sum += static_cast<double>(sample) / 256.0;
      } else {
        sum += base[y * stride + x];
      }
      ++count;
    }
  }
  CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
  return count ? rdx_present::LumaCodeValue(sum / count, IsFullRange(format)) : NAN;
}

}  // namespace rdx_present

namespace {

// The matrix VideoToolbox attached from the format description: the stream's VUI, or BT.601 for an untagged stream
// (formatForSps tags it so), which is also the reading of anything unrecognised.
rdx_present::YcbcrMatrix MatrixOf(CVPixelBufferRef frame) {
  using rdx_present::YcbcrMatrix;
  CFTypeRef value = CVBufferCopyAttachment(frame, kCVImageBufferYCbCrMatrixKey, nullptr);
  if (!value) return YcbcrMatrix::kBt601;
  YcbcrMatrix matrix = YcbcrMatrix::kBt601;
  if (CFEqual(value, kCVImageBufferYCbCrMatrix_ITU_R_709_2)) matrix = YcbcrMatrix::kBt709;
  else if (CFEqual(value, kCVImageBufferYCbCrMatrix_ITU_R_2020)) matrix = YcbcrMatrix::kBt2020;
  else if (CFEqual(value, kCVImageBufferYCbCrMatrix_SMPTE_240M_1995)) matrix = YcbcrMatrix::kSmpte240;
  CFRelease(value);
  return matrix;
}

rdx_present::ChromaSiting SitingOf(CVPixelBufferRef frame) {
  using rdx_present::ChromaSiting;
  CFTypeRef value = CVBufferCopyAttachment(frame, kCVImageBufferChromaLocationTopFieldKey, nullptr);
  if (!value) return ChromaSiting::kLeft;
  ChromaSiting siting = ChromaSiting::kLeft;
  if (CFEqual(value, kCVImageBufferChromaLocation_Center)) siting = ChromaSiting::kCenter;
  else if (CFEqual(value, kCVImageBufferChromaLocation_TopLeft)) siting = ChromaSiting::kTopLeft;
  else if (CFEqual(value, kCVImageBufferChromaLocation_Top)) siting = ChromaSiting::kTop;
  else if (CFEqual(value, kCVImageBufferChromaLocation_BottomLeft)) siting = ChromaSiting::kBottomLeft;
  else if (CFEqual(value, kCVImageBufferChromaLocation_Bottom)) siting = ChromaSiting::kBottom;
  CFRelease(value);
  return siting;
}

// The fragment shader's constant buffer; the layout matches `Conversion` in kShaderPrefix.
struct ShaderConversion {
  float r[4], g[4], b[4], offset[4];
  float chroma_shift[2];
  float padding[2];
};

ShaderConversion ConversionOf(CVPixelBufferRef frame, uint32_t width, uint32_t height) {
  const OSType format = CVPixelBufferGetPixelFormatType(frame);
  const rdx_present::YcbcrConversion conversion =
      rdx_present::ConversionFor(MatrixOf(frame), IsFullRange(format));
  ShaderConversion out{};
  float* rows[3] = {out.r, out.g, out.b};
  for (int i = 0; i < 3; ++i) {
    std::copy(conversion.rows[i], conversion.rows[i] + 3, rows[i]);
    out.offset[i] = conversion.offset[i];
  }
  // 4:4:4 chroma samples are co-located 1:1 with luma pixels (zero chroma shift).
  if (Is444(format)) {
    out.chroma_shift[0] = 0.0f;
    out.chroma_shift[1] = 0.0f;
  } else {
    const std::array<float, 2> shift = rdx_present::ChromaShift(SitingOf(frame), width, height);
    out.chroma_shift[0] = shift[0];
    out.chroma_shift[1] = shift[1];
  }
  return out;
}

}  // namespace

namespace rdx_present {

bool ReadNv12(CVPixelBufferRef buffer, const std::function<void(const Nv12Planes&)>& read) {
  const OSType format = CVPixelBufferGetPixelFormatType(buffer);
  if (!IsBiPlanarYCbCr(format) || CVPixelBufferGetPlaneCount(buffer) != 2) return false;
  if (CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return false;
  const size_t width = CVPixelBufferGetWidthOfPlane(buffer, 0);
  const size_t height = CVPixelBufferGetHeightOfPlane(buffer, 0);
  const uint8_t* y_base = static_cast<const uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(buffer, 0));
  const size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0);
  const uint8_t* uv_base = static_cast<const uint8_t*>(CVPixelBufferGetBaseAddressOfPlane(buffer, 1));
  const size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1);
  const size_t uv_plane_w = CVPixelBufferGetWidthOfPlane(buffer, 1);
  const size_t uv_plane_h = CVPixelBufferGetHeightOfPlane(buffer, 1);
  const size_t chroma_width = (width + 1) / 2, chroma_height = (height + 1) / 2;
  const bool is444 = Is444(format);
  const bool tenBit = Is10Bit(format);
  const size_t bpp = tenBit ? 2u : 1u;
  const size_t expected_uv_w = is444 ? width : chroma_width;
  const size_t expected_uv_h = is444 ? height : chroma_height;
  const bool readable = y_base && uv_base && width && height && y_stride >= width * bpp &&
                        uv_stride >= expected_uv_w * 2 * bpp && uv_plane_w == expected_uv_w &&
                        uv_plane_h == expected_uv_h;
  if (readable) {
    Nv12Planes planes;
    planes.width = width;
    planes.height = height;
    planes.matrix = MatrixOf(buffer);
    planes.full_range = IsFullRange(format);
    if (!is444 && !tenBit) {
      planes.y = y_base;
      planes.y_stride = y_stride;
      planes.uv = uv_base;
      planes.uv_stride = uv_stride;
      read(planes);
    } else {
      std::vector<uint8_t> y_out(width * height);
      std::vector<uint8_t> uv_out(chroma_width * 2 * chroma_height);
      for (size_t r = 0; r < height; ++r) {
        if (tenBit) {
          const uint8_t* row = y_base + r * y_stride;
          uint8_t* dst = y_out.data() + r * width;
          for (size_t x = 0; x < width; ++x) dst[x] = static_cast<uint8_t>(ReadU16Unaligned(row + x * 2) >> 8);
        } else {
          std::memcpy(y_out.data() + r * width, y_base + r * y_stride, width);
        }
      }
      const auto sampleUv = [&](size_t x, size_t y, uint32_t& cb, uint32_t& cr) {
        if (tenBit) {
          const uint8_t* row = uv_base + y * uv_stride;
          cb += static_cast<uint32_t>(ReadU16Unaligned(row + x * 4) >> 8);
          cr += static_cast<uint32_t>(ReadU16Unaligned(row + x * 4 + 2) >> 8);
        } else {
          const uint8_t* row = uv_base + y * uv_stride;
          cb += row[x * 2];
          cr += row[x * 2 + 1];
        }
      };
      for (size_t cy = 0; cy < chroma_height; ++cy) {
        uint8_t* dst = uv_out.data() + cy * chroma_width * 2;
        for (size_t cx = 0; cx < chroma_width; ++cx) {
          if (is444) {
            const size_t y0 = std::min(cy * 2, height - 1), y1 = std::min(y0 + 1, height - 1);
            const size_t x0 = std::min(cx * 2, width - 1), x1 = std::min(x0 + 1, width - 1);
            uint32_t cb = 0, cr = 0;
            sampleUv(x0, y0, cb, cr);
            sampleUv(x1, y0, cb, cr);
            sampleUv(x0, y1, cb, cr);
            sampleUv(x1, y1, cb, cr);
            dst[cx * 2] = static_cast<uint8_t>((cb + 2) / 4);
            dst[cx * 2 + 1] = static_cast<uint8_t>((cr + 2) / 4);
          } else {
            uint32_t cb = 0, cr = 0;
            sampleUv(cx, cy, cb, cr);
            dst[cx * 2] = static_cast<uint8_t>(cb);
            dst[cx * 2 + 1] = static_cast<uint8_t>(cr);
          }
        }
      }
      planes.y = y_out.data();
      planes.y_stride = width;
      planes.uv = uv_out.data();
      planes.uv_stride = chroma_width * 2;
      read(planes);
    }
  }
  CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
  return readable;
}

}  // namespace rdx_present

namespace {

// What both libraries start with: the full-screen triangle, its UV sub-rect, and the conversion's constant buffer.
NSString* const kShaderPrefix = @R"(
#include <metal_stdlib>
using namespace metal;
struct Varyings { float4 position [[position]]; float2 uv; };
struct SubRect { float2 origin; float2 size; };
vertex Varyings presenter_vertex(uint id [[vertex_id]], constant SubRect& r [[buffer(0)]]) {
  float2 uv = float2((id << 1) & 2, id & 2);
  Varyings out;
  out.position = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
  out.uv = r.origin + uv * r.size;
  return out;
}
struct Conversion { float4 r; float4 g; float4 b; float4 offset; float2 chroma_shift; };
)";

// The base library: every frame is drawn with it, so a failure to build it is the presenter's failure.
NSString* const kBaseSource = @R"(
// NV12: luma nearest at 1:1 (linear when scaled), chroma bilinear at its siting, then the stream's matrix and range.
fragment float4 presenter_fragment(Varyings in [[stage_in]], texture2d<float> luma [[texture(0)]],
                                   texture2d<float> chroma [[texture(1)]], sampler luma_sampler [[sampler(0)]],
                                   sampler chroma_sampler [[sampler(1)]], constant Conversion& c [[buffer(0)]]) {
  const float3 ycbcr = float3(luma.sample(luma_sampler, in.uv).r, chroma.sample(chroma_sampler, in.uv + c.chroma_shift).rg) - c.offset.xyz;
  return float4(dot(c.r.xyz, ycbcr), dot(c.g.xyz, ycbcr), dot(c.b.xyz, ycbcr), 1);
}
)";

// The sharp scaler's library, built apart: a compiler that refuses it leaves the presenter drawing bilinear.
NSString* const kSharpSource = @R"(
// ---- The sharp scalers: clamped 4x4 Lanczos2, EASU (edge-adaptive upscale), and RCAS (contrast-adaptive sharpen) ----
// All work on luma normalised to 0-1 between the stream's black and white (for neutral grey that is the grey RGB would
// hold), and the output pass adds the frame's chroma, sampled bilinearly/trilinearly (or nearest for 1:1 4:4:4) at the
// output pixel, as it converts. Keeping intermediates single-channel (R8Unorm for 8-bit, R16Unorm for 10-bit) stays
// inside the frame budget at 3456x2234 while preserving 10-bit precision. EASU and RCAS follow AMD's FidelityFX Super
// Resolution 1 (THIRD-PARTY-NOTICES.md); clamped 4x4 Lanczos2 matches WebGL2 picture.js.
struct Upscale { float2 origin; float2 ratio; int2 source_max; float black; float gain; };
struct Lanczos { uint mip_level; float black; float gain; float padding; };
struct Sharpen { float attenuation; };

float easu_read(texture2d<float, access::read> luma, int2 at, constant Upscale& u) {
  return (luma.read(uint2(clamp(at, int2(0), u.source_max))).r - u.black) * u.gain;
}

float lanczos2_weight(float x) {
  const float ax = abs(x);
  if (ax < 1e-5f) return 1.0f;
  if (ax >= 2.0f) return 0.0f;
  const float px = 3.141592653589793f * ax;
  return (sin(px) / px) * (sin(px * 0.5f) / (px * 0.5f));
}

float lanczos2_read(texture2d<float, access::read> luma, int2 coord, int2 max_coord, uint level, float black, float gain) {
  return (luma.read(uint2(clamp(coord, int2(0), max_coord)), level).r - black) * gain;
}

// Clamped 4x4 Lanczos2 luma sample at `level`, with anti-ringing min/max clamp to the 2x2 enclosing texels.
float sample_lanczos2_luma(texture2d<float, access::read> luma, float2 uv, uint level, float black, float gain) {
  const int2 tex_size = int2(luma.get_width(level), luma.get_height(level));
  const float2 p = uv * float2(tex_size) - 0.5f;
  const int2 base = int2(floor(p));
  const float2 f = p - float2(base);
  const int2 max_coord = tex_size - int2(1);

  float4 wx = float4(lanczos2_weight(f.x + 1.0f), lanczos2_weight(f.x),
                     lanczos2_weight(1.0f - f.x), lanczos2_weight(2.0f - f.x));
  wx /= (wx.x + wx.y + wx.z + wx.w);
  float4 wy = float4(lanczos2_weight(f.y + 1.0f), lanczos2_weight(f.y),
                     lanczos2_weight(1.0f - f.y), lanczos2_weight(2.0f - f.y));
  wy /= (wy.x + wy.y + wy.z + wy.w);

  const float r0 = wx.x * lanczos2_read(luma, base + int2(-1, -1), max_coord, level, black, gain)
                 + wx.y * lanczos2_read(luma, base + int2(0, -1), max_coord, level, black, gain)
                 + wx.z * lanczos2_read(luma, base + int2(1, -1), max_coord, level, black, gain)
                 + wx.w * lanczos2_read(luma, base + int2(2, -1), max_coord, level, black, gain);

  const float t00 = lanczos2_read(luma, base + int2(0, 0), max_coord, level, black, gain);
  const float t10 = lanczos2_read(luma, base + int2(1, 0), max_coord, level, black, gain);
  const float r1 = wx.x * lanczos2_read(luma, base + int2(-1, 0), max_coord, level, black, gain)
                 + wx.y * t00
                 + wx.z * t10
                 + wx.w * lanczos2_read(luma, base + int2(2, 0), max_coord, level, black, gain);

  const float t01 = lanczos2_read(luma, base + int2(0, 1), max_coord, level, black, gain);
  const float t11 = lanczos2_read(luma, base + int2(1, 1), max_coord, level, black, gain);
  const float r2 = wx.x * lanczos2_read(luma, base + int2(-1, 1), max_coord, level, black, gain)
                 + wx.y * t01
                 + wx.z * t11
                 + wx.w * lanczos2_read(luma, base + int2(2, 1), max_coord, level, black, gain);

  const float r3 = wx.x * lanczos2_read(luma, base + int2(-1, 2), max_coord, level, black, gain)
                 + wx.y * lanczos2_read(luma, base + int2(0, 2), max_coord, level, black, gain)
                 + wx.z * lanczos2_read(luma, base + int2(1, 2), max_coord, level, black, gain)
                 + wx.w * lanczos2_read(luma, base + int2(2, 2), max_coord, level, black, gain);

  const float y = wy.x * r0 + wy.y * r1 + wy.z * r2 + wy.w * r3;
  const float low = min(min(t00, t10), min(t01, t11));
  const float high = max(max(t00, t10), max(t01, t11));
  return clamp(y, low, high);
}

// Single-pass clamped 4x4 Lanczos2 into RGB (Filter::kAuto on downscales and mild upscales < 1.15x).
fragment float4 lanczos2_fragment(Varyings in [[stage_in]], texture2d<float, access::read> luma [[texture(0)]],
                                  texture2d<float> chroma [[texture(1)]], sampler chroma_sampler [[sampler(0)]],
                                  constant Conversion& c [[buffer(0)]], constant Lanczos& l [[buffer(1)]]) {
  const float y = sample_lanczos2_luma(luma, in.uv, l.mip_level, c.offset.x, c.r.x);
  const float2 cbcr = chroma.sample(chroma_sampler, in.uv + c.chroma_shift).rg - c.offset.yz;
  return float4(y + float3(dot(c.r.yz, cbcr), dot(c.g.yz, cbcr), dot(c.b.yz, cbcr)), 1);
}

// First pass of Filter::kSharp on downscales and mild upscales: clamped 4x4 Lanczos2 luma into the intermediate.
fragment float4 lanczos2_luma_fragment(Varyings in [[stage_in]], texture2d<float, access::read> luma [[texture(0)]],
                                       constant Lanczos& l [[buffer(0)]]) {
  const float y = sample_lanczos2_luma(luma, in.uv, l.mip_level, l.black, l.gain);
  return float4(saturate(y), 0, 0, 1);
}

// One of the four texels around the output pixel adds its weight to the edge direction and to its confidence ("len"),
// from the five lumas in a cross around it.
void easu_set(thread float2& dir, thread float& len, float weight, float a, float b, float c, float d, float e) {
  const float run_x = max(abs(d - c), abs(c - b));
  const float edge_x = d - b;
  dir.x += edge_x * weight;
  const float sure_x = run_x > 0.0 ? saturate(abs(edge_x) / run_x) : 0.0;
  len += sure_x * sure_x * weight;
  const float run_y = max(abs(e - c), abs(c - a));
  const float edge_y = e - a;
  dir.y += edge_y * weight;
  const float sure_y = run_y > 0.0 ? saturate(abs(edge_y) / run_y) : 0.0;
  len += sure_y * sure_y * weight;
}

// A tap's weight: a Lanczos-like kernel stretched along the edge, narrowed across it, with a negative lobe whose depth
// follows how sure the edge is.
void easu_tap(thread float& sum, thread float& total, float value, float2 offset, float2 dir, float2 stretch, float lobe,
              float clip) {
  const float2 v = float2(offset.x * dir.x + offset.y * dir.y, -offset.x * dir.y + offset.y * dir.x) * stretch;
  const float d2 = min(dot(v, v), clip);
  float w_b = 0.4 * d2 - 1.0;
  float w_a = lobe * d2 - 1.0;
  w_b *= w_b;
  w_a *= w_a;
  w_b = 1.5625 * w_b - 0.5625;
  const float w = w_b * w_a;
  sum += value * w;
  total += w;
}

fragment float4 easu_fragment(Varyings in [[stage_in]], texture2d<float, access::read> luma [[texture(0)]],
                              constant Upscale& u [[buffer(0)]]) {
  // The output pixel's centre in source texels; f is the texel at or before it, pp how far past that texel's centre.
  const float2 p = u.origin + in.position.xy * u.ratio - 0.5;
  const int2 f = int2(floor(p));
  const float2 pp = p - float2(f);
  //     b c
  //   e f g h
  //   i j k l
  //     n o
  const float b = easu_read(luma, f + int2(0, -1), u), c = easu_read(luma, f + int2(1, -1), u);
  const float e = easu_read(luma, f + int2(-1, 0), u), vf = easu_read(luma, f, u);
  const float g = easu_read(luma, f + int2(1, 0), u), h = easu_read(luma, f + int2(2, 0), u);
  const float i = easu_read(luma, f + int2(-1, 1), u), j = easu_read(luma, f + int2(0, 1), u);
  const float k = easu_read(luma, f + int2(1, 1), u), l = easu_read(luma, f + int2(2, 1), u);
  const float n = easu_read(luma, f + int2(0, 2), u), o = easu_read(luma, f + int2(1, 2), u);
  float2 dir = float2(0);
  float len = 0;
  easu_set(dir, len, (1 - pp.x) * (1 - pp.y), b, e, vf, g, j);
  easu_set(dir, len, pp.x * (1 - pp.y), c, vf, g, h, k);
  easu_set(dir, len, (1 - pp.x) * pp.y, vf, i, j, k, n);
  easu_set(dir, len, pp.x * pp.y, g, j, k, l, o);
  // A flat area has no direction: any one gives the same picture.
  const float dir2 = dot(dir, dir);
  const bool flat = dir2 < 1.0 / 32768.0;
  dir = flat ? float2(1, 0) : dir * rsqrt(dir2);
  len = len * 0.5;
  len *= len;
  // Along a diagonal the kernel is stretched by up to sqrt(2) so its taps still reach the same distance.
  const float stretch = dot(dir, dir) / max(abs(dir.x), abs(dir.y));
  const float2 scale = float2(1.0 + (stretch - 1.0) * len, 1.0 - 0.5 * len);
  const float lobe = 0.5 + len * ((0.25 - 0.04) - 0.5);
  const float clip = 1.0 / lobe;
  float sum = 0;
  float total = 0;
  easu_tap(sum, total, b, float2(0, -1) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, c, float2(1, -1) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, e, float2(-1, 0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, vf, float2(0, 0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, g, float2(1, 0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, h, float2(2, 0) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, i, float2(-1, 1) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, j, float2(0, 1) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, k, float2(1, 1) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, l, float2(2, 1) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, n, float2(0, 2) - pp, dir, scale, lobe, clip);
  easu_tap(sum, total, o, float2(1, 2) - pp, dir, scale, lobe, clip);
  // Never outside the four texels the pixel lies among, so the negative lobes cannot ring past the nearest values.
  const float low = min(min(vf, g), min(j, k)), high = max(max(vf, g), max(j, k));
  return float4(saturate(clamp(sum / total, low, high)), 0, 0, 1);
}

float rcas_read(texture2d<float, access::read> enlarged, int2 at) {
  return enlarged.read(uint2(clamp(at, int2(0), int2(enlarged.get_width() - 1, enlarged.get_height() - 1)))).r;
}

// Clamped luma RCAS: subtracts cardinal neighbours as far as black/white headroom allows without clipping.
float rcas_luma(float e, float b, float d, float f, float h, float attenuation) {
  const float low = min(min(b, d), min(f, h)), high = max(max(b, d), max(f, h));
  const float hit_low = min(low, e) / max(4.0 * high, 1.0 / 1024.0);
  const float hit_high = (1.0 - max(high, e)) / min(4.0 * low - 4.0, -1.0 / 1024.0);
  const float lobe = max(-0.1875, min(max(-hit_low, hit_high), 0.0)) * attenuation;
  return saturate((lobe * (b + d + f + h) + e) / (4.0 * lobe + 1.0));
}

// RCAS over the intermediate luma texture, then chroma conversion to RGB.
fragment float4 rcas_fragment(Varyings in [[stage_in]], texture2d<float, access::read> enlarged [[texture(0)]],
                              texture2d<float> chroma [[texture(1)]], sampler chroma_sampler [[sampler(0)]],
                              constant Conversion& c [[buffer(0)]], constant Sharpen& s [[buffer(1)]]) {
  const int2 at = int2(in.position.xy);
  const float e = rcas_read(enlarged, at);
  const float b = rcas_read(enlarged, at + int2(0, -1)), d = rcas_read(enlarged, at + int2(-1, 0));
  const float f = rcas_read(enlarged, at + int2(1, 0)), h = rcas_read(enlarged, at + int2(0, 1));
  const float y = rcas_luma(e, b, d, f, h, s.attenuation);
  const float2 cbcr = chroma.sample(chroma_sampler, in.uv + c.chroma_shift).rg - c.offset.yz;
  // y is the luma term of every row of the matrix already: each row's first coefficient is the gain it was scaled by.
  return float4(y + float3(dot(c.r.yz, cbcr), dot(c.g.yz, cbcr), dot(c.b.yz, cbcr)), 1);
}

// Single-pass 1:1 clamped luma RCAS into RGB (Filter::kSharp at 1:1).
fragment float4 nearest_rcas_fragment(Varyings in [[stage_in]], texture2d<float, access::read> luma [[texture(0)]],
                                      texture2d<float> chroma [[texture(1)]], sampler chroma_sampler [[sampler(0)]],
                                      constant Conversion& c [[buffer(0)]], constant Sharpen& s [[buffer(1)]]) {
  const int2 tex_size = int2(luma.get_width(), luma.get_height());
  const int2 max_coord = tex_size - int2(1);
  const int2 at = clamp(int2(floor(in.uv * float2(tex_size))), int2(0), max_coord);
  const float black = c.offset.x, gain = c.r.x;
  const float e = saturate((luma.read(uint2(at)).r - black) * gain);
  const float b = saturate((luma.read(uint2(clamp(at + int2(0, -1), int2(0), max_coord))).r - black) * gain);
  const float d = saturate((luma.read(uint2(clamp(at + int2(-1, 0), int2(0), max_coord))).r - black) * gain);
  const float f = saturate((luma.read(uint2(clamp(at + int2(1, 0), int2(0), max_coord))).r - black) * gain);
  const float h = saturate((luma.read(uint2(clamp(at + int2(0, 1), int2(0), max_coord))).r - black) * gain);
  const float y = rcas_luma(e, b, d, f, h, s.attenuation);
  const float2 cbcr = chroma.sample(chroma_sampler, in.uv + c.chroma_shift).rg - c.offset.yz;
  return float4(y + float3(dot(c.r.yz, cbcr), dot(c.g.yz, cbcr), dot(c.b.yz, cbcr)), 1);
}
)";

}  // namespace

@implementation RDXMetalLayer {
  std::atomic<bool> _hasPendingFrames;
}

- (BOOL)hasPendingFrames {
  return _hasPendingFrames.load(std::memory_order_seq_cst);
}

- (void)setHasPendingFrames:(BOOL)hasPendingFrames {
  _hasPendingFrames.store(hasPendingFrames != NO, std::memory_order_seq_cst);
}
@end

@implementation RDXLayerStack {
  CAShapeLayer* _mask;
  id<MTLDevice> _device;
  id<MTLCommandQueue> _commands;
  id<MTLRenderPipelineState> _pipeline, _easu, _easu16, _rcas, _lanczos2, _lanczos2Luma, _lanczos2Luma16, _nearestRcas;
  id<MTLSamplerState> _nearest, _linear, _linearMip;
  CVMetalTextureCacheRef _textures;
  std::atomic<rdx_present::Filter> _filter;
  os_unfair_lock _uvLock;
  rdx_present::UvRect _uvRect;
  rdx_present::PixelSize _uncroppedDrawable;  // main thread: last uncropped DrawableSize for hysteresis
  // The sharp scalers' luma intermediate (at target size, R8Unorm for 8-bit or R16Unorm for 10-bit), and optional
  // mipmapped plane copies populated only when downscaling past 0.5x. Render queue only; replaced when size/format changes.
  id<MTLTexture> _enlarged, _lumaMip, _chromaMip;
  size_t _lastFrameWidth, _lastFrameHeight;
  OSType _lastFrameFormat;
  uint32_t _framesSinceCacheFlush;
}

- (instancetype)initWithScale:(CGFloat)scale error:(NSString**)error {
  if (!(self = [super init])) return nil;
  const auto fail = [&](NSString* message) -> RDXLayerStack* {
    if (error) *error = message;
    return nil;
  };
  _filter = rdx_present::Filter::kBilinear;
  _uvLock = OS_UNFAIR_LOCK_INIT;
  _uvRect = {};
  _uncroppedDrawable = {};
  _lastFrameWidth = 0;
  _lastFrameHeight = 0;
  _lastFrameFormat = 0;
  _framesSinceCacheFlush = 0;
  _device = MTLCreateSystemDefaultDevice();
  if (!_device) return fail(@"no Metal device");
  _commands = [_device newCommandQueue];
  if (!_commands) return fail(@"Metal command queue unavailable");
  NSError* compileError = nil;
  const auto libraryOf = [&](NSString* body) {
    return [_device newLibraryWithSource:[kShaderPrefix stringByAppendingString:body] options:nil error:&compileError];
  };
  const auto pipelineFor = [&](id<MTLLibrary> library, NSString* fragment, MTLPixelFormat format) -> id<MTLRenderPipelineState> {
    if (!library) return nil;
    MTLRenderPipelineDescriptor* pipeline = [MTLRenderPipelineDescriptor new];
    pipeline.vertexFunction = [library newFunctionWithName:@"presenter_vertex"];
    pipeline.fragmentFunction = [library newFunctionWithName:fragment];
    pipeline.colorAttachments[0].pixelFormat = format;
    return [_device newRenderPipelineStateWithDescriptor:pipeline error:&compileError];
  };
  _pipeline = pipelineFor(libraryOf(kBaseSource), @"presenter_fragment", MTLPixelFormatBGRA8Unorm);
  if (!_pipeline) return fail(@"Metal pipeline unavailable");
  // Optional: without them, the sharp scalers degrade gracefully to bilinear/nearest.
  id<MTLLibrary> sharp = libraryOf(kSharpSource);
  _easu = pipelineFor(sharp, @"easu_fragment", MTLPixelFormatR8Unorm);
  _easu16 = pipelineFor(sharp, @"easu_fragment", MTLPixelFormatR16Unorm);
  _rcas = pipelineFor(sharp, @"rcas_fragment", MTLPixelFormatBGRA8Unorm);
  _lanczos2 = pipelineFor(sharp, @"lanczos2_fragment", MTLPixelFormatBGRA8Unorm);
  _lanczos2Luma = pipelineFor(sharp, @"lanczos2_luma_fragment", MTLPixelFormatR8Unorm);
  _lanczos2Luma16 = pipelineFor(sharp, @"lanczos2_luma_fragment", MTLPixelFormatR16Unorm);
  _nearestRcas = pipelineFor(sharp, @"nearest_rcas_fragment", MTLPixelFormatBGRA8Unorm);
  if (!_rcas) _easu = _easu16 = _lanczos2Luma = _lanczos2Luma16 = nil;
  MTLSamplerDescriptor* sampler = [MTLSamplerDescriptor new];
  sampler.sAddressMode = sampler.tAddressMode = MTLSamplerAddressModeClampToEdge;
  sampler.minFilter = sampler.magFilter = MTLSamplerMinMagFilterNearest;
  sampler.mipFilter = MTLSamplerMipFilterNotMipmapped;
  _nearest = [_device newSamplerStateWithDescriptor:sampler];
  sampler.minFilter = sampler.magFilter = MTLSamplerMinMagFilterLinear;
  _linear = [_device newSamplerStateWithDescriptor:sampler];
  sampler.mipFilter = MTLSamplerMipFilterLinear;
  _linearMip = [_device newSamplerStateWithDescriptor:sampler];
  if (!_nearest || !_linear || !_linearMip) return fail(@"Metal sampler state unavailable");
  if (CVMetalTextureCacheCreate(kCFAllocatorDefault, nil, _device, nil, &_textures) != kCVReturnSuccess || !_textures) {
    return fail(@"Metal texture cache unavailable");
  }
  _layer = [RDXMetalLayer layer];
  _layer.device = _device;
  _layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
  _layer.framebufferOnly = YES;
  _layer.presentsWithTransaction = NO;
  // Display sync is macOS's alone and is turned off by the AppKit part when it shows the layer (appkit-display.mm).
  _layer.maximumDrawableCount = 2;
  _layer.allowsNextDrawableTimeout = YES;
  _layer.opaque = YES;
  _layer.contentsScale = scale;
  _layer.hidden = YES;
  CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
  _layer.colorspace = srgb;
  CGColorSpaceRelease(srgb);
  _layer.actions = @{@"bounds": [NSNull null], @"position": [NSNull null], @"hidden": [NSNull null],
                     @"contents": [NSNull null], @"frame": [NSNull null]};
  _mask = [CAShapeLayer layer];
  _mask.fillRule = kCAFillRuleEvenOdd;
  _mask.actions = @{@"path": [NSNull null], @"bounds": [NSNull null], @"position": [NSNull null]};
  _container = [CALayer layer];
  _container.geometryFlipped = YES;
  _container.masksToBounds = YES;
  _container.actions = @{@"bounds": [NSNull null], @"position": [NSNull null], @"sublayers": [NSNull null]};
  [_container addSublayer:_layer];
  // Leave _container.mask nil until holes are actually present so Core Animation can promote the
  // opaque CAMetalLayer onto the Direct-to-Display hardware scanout plane without an offscreen pass.
  _container.mask = nil;
  return self;
}

- (void)dealloc {
  if (_textures) CFRelease(_textures);
}

- (rdx_present::UvRect)uvRect {
  os_unfair_lock_lock(&_uvLock);
  const rdx_present::UvRect uv = _uvRect;
  os_unfair_lock_unlock(&_uvLock);
  return uv;
}

- (CGSize)applyLayout:(const Layout&)layout scale:(CGFloat)viewScale {
  return [self applyLayout:layout scale:viewScale decoded:CGSizeZero isBounded:NO];
}

- (CGSize)applyLayout:(const Layout&)layout scale:(CGFloat)viewScale decoded:(CGSize)decoded {
  return [self applyLayout:layout scale:viewScale decoded:decoded isBounded:YES];
}

- (CGSize)applyLayout:(const Layout&)layout scale:(CGFloat)viewScale decoded:(CGSize)decoded isBounded:(BOOL)isBounded {
  const CGFloat scale = viewScale > 0 ? viewScale : _layer.contentsScale;
  const double zoom = layout.zoom;
  const CGRect frame = CGRectMake(layout.x * zoom, layout.y * zoom, layout.width * zoom, layout.height * zoom);
  CGMutablePathRef path = nullptr;
  if (!layout.holes.empty()) {
    path = CGPathCreateMutable();
    CGPathAddRect(path, nullptr, _container.bounds);
    for (const CGRect& hole : layout.holes)
      CGPathAddRect(path, nullptr, CGRectMake(hole.origin.x * zoom, hole.origin.y * zoom, hole.size.width * zoom, hole.size.height * zoom));
  }
  const CGSize bounds = _container.bounds.size;
  const PixelSize own{frame.size.width * scale, frame.size.height * scale};
  const PixelSize previous =
      _uncroppedDrawable.width >= 1 && _uncroppedDrawable.height >= 1
          ? _uncroppedDrawable
          : PixelSize{_layer.drawableSize.width, _layer.drawableSize.height};
  const PixelSize drawable =
      isBounded ? DrawableSize(own, {bounds.width * scale, bounds.height * scale}, {decoded.width, decoded.height},
                               previous)
                : PixelSize{std::round(own.width), std::round(own.height)};
  _uncroppedDrawable = drawable;
  rdx_present::LayerCrop crop{frame, drawable, rdx_present::UvRect{}, false};
#if TARGET_OS_IOS
  if (isBounded) crop = rdx_present::CropZoomedLayer(frame, _container.bounds, scale, drawable);
#endif
  os_unfair_lock_lock(&_uvLock);
  _uvRect = crop.uv;
  os_unfair_lock_unlock(&_uvLock);
  const CGSize target = CGSizeMake(crop.drawable.width, crop.drawable.height);
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  _layer.contentsScale = scale;
  _layer.frame = crop.layer_frame;
  // Set here, on the main thread, with the frame it belongs to; the render queue only reads drawables.
  if (target.width >= 1 && target.height >= 1 && !CGSizeEqualToSize(_layer.drawableSize, target)) _layer.drawableSize = target;
  if (path) {
    _mask.frame = _container.bounds;
    _mask.path = path;
    if (_container.mask != _mask) _container.mask = _mask;
  } else {
    if (_container.mask != nil) _container.mask = nil;
    if (_mask.path != nullptr) _mask.path = nullptr;
  }
  [CATransaction commit];
  if (path) CGPathRelease(path);
  return target;
}

- (void)setLayerHidden:(BOOL)hidden {
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  _layer.hidden = hidden;
  [CATransaction commit];
}

// A Metal view of one plane of `frame`, or null.
- (CVMetalTextureRef)plane:(size_t)plane of:(CVPixelBufferRef)frame format:(MTLPixelFormat)format {
  CVMetalTextureRef texture = nullptr;
  CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _textures, frame, nil, format, CVPixelBufferGetWidthOfPlane(frame, plane),
                                            CVPixelBufferGetHeightOfPlane(frame, plane), plane, &texture);
  if (texture && !CVMetalTextureGetTexture(texture)) {
    CFRelease(texture);
    return nullptr;
  }
  return texture;
}

- (void)setFilter:(rdx_present::Filter)filter { _filter = filter; }

// `current` when it has this size and pixel format, else a new private intermediate texture to render into and read back from, or nil.
- (id<MTLTexture>)intermediate:(id<MTLTexture>)current width:(NSUInteger)width height:(NSUInteger)height
                        format:(MTLPixelFormat)format {
  if (current && current.width == width && current.height == height && current.pixelFormat == format) return current;
  MTLTextureDescriptor* description = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:format
                                                                                         width:width height:height mipmapped:NO];
  description.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
  description.storageMode = MTLStorageModePrivate;
  return [_device newTextureWithDescriptor:description];
}

// `current` when it has this size, pixel format, and mipmap chain, else a new private mipmapped texture, or nil.
- (id<MTLTexture>)mipmapped:(id<MTLTexture>)current width:(NSUInteger)width height:(NSUInteger)height
                     format:(MTLPixelFormat)format {
  if (current && current.width == width && current.height == height && current.pixelFormat == format &&
      current.mipmapLevelCount > 1)
    return current;
  MTLTextureDescriptor* description = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:format
                                                                                         width:width height:height mipmapped:YES];
  description.usage = MTLTextureUsageShaderRead;
  description.storageMode = MTLStorageModePrivate;
  return [_device newTextureWithDescriptor:description];
}

// One full-screen pass of `pipeline` into `target` sampling `uv`; `bind` sets what the fragment stage reads.
static void EncodePass(id<MTLCommandBuffer> commands, id<MTLTexture> target, id<MTLRenderPipelineState> pipeline,
                       const rdx_present::UvRect& uv, void (^bind)(id<MTLRenderCommandEncoder> encoder)) {
  MTLRenderPassDescriptor* pass = [MTLRenderPassDescriptor renderPassDescriptor];
  pass.colorAttachments[0].texture = target;
  pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
  pass.colorAttachments[0].storeAction = MTLStoreActionStore;
  id<MTLRenderCommandEncoder> encoder = [commands renderCommandEncoderWithDescriptor:pass];
  [encoder setRenderPipelineState:pipeline];
  const struct {
    float origin[2];
    float size[2];
  } subRect = {{uv.u0, uv.v0}, {uv.u_scale, uv.v_scale}};
  [encoder setVertexBytes:&subRect length:sizeof(subRect) atIndex:0];
  bind(encoder);
  [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
  [encoder endEncoding];
}

- (void)flushTextureCache {
  if (_textures) CVMetalTextureCacheFlush(_textures, 0);
  _lastFrameWidth = 0;
  _lastFrameHeight = 0;
  _lastFrameFormat = 0;
  _framesSinceCacheFlush = 0;
}

- (id<MTLCommandBuffer>)encode:(CVPixelBufferRef)frame into:(id<MTLTexture>)target {
  return [self encode:frame into:target completed:nil];
}

- (id<MTLCommandBuffer>)encode:(CVPixelBufferRef)frame into:(id<MTLTexture>)target
                     completed:(void (^)(id<MTLCommandBuffer> done))extraCompleted {
  if (!frame || !target || !_commands || !_textures) return nil;
  const OSType format = CVPixelBufferGetPixelFormatType(frame);
  if (!IsBiPlanarYCbCr(format) || CVPixelBufferGetPlaneCount(frame) != 2) return nil;
  const size_t width = CVPixelBufferGetWidthOfPlane(frame, 0), height = CVPixelBufferGetHeightOfPlane(frame, 0);
  constexpr uint32_t kTextureCacheFlushInterval = 300;
  const bool formatChanged =
      _lastFrameWidth != 0 && (_lastFrameWidth != width || _lastFrameHeight != height || _lastFrameFormat != format);
  if (formatChanged || ++_framesSinceCacheFlush >= kTextureCacheFlushInterval) {
    CVMetalTextureCacheFlush(_textures, 0);
    _framesSinceCacheFlush = 0;
  }
  _lastFrameWidth = width;
  _lastFrameHeight = height;
  _lastFrameFormat = format;
  const bool tenBit = Is10Bit(format);
  const bool is444 = Is444(format);
  const MTLPixelFormat lumaFormat = tenBit ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
  const MTLPixelFormat chromaFormat = tenBit ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm;
  CVMetalTextureRef luma = [self plane:0 of:frame format:lumaFormat];
  CVMetalTextureRef chroma = luma ? [self plane:1 of:frame format:chromaFormat] : nullptr;
  if (!chroma) {
    if (luma) CFRelease(luma);
    return nil;
  }
  id<MTLCommandBuffer> commands = [_commands commandBuffer];
  if (!commands) {
    CFRelease(luma);
    CFRelease(chroma);
    return nil;
  }
  const rdx_present::UvRect uv = [self uvRect];
  const uint32_t effWidth = std::max<uint32_t>(
      1u, static_cast<uint32_t>(std::lround(static_cast<double>(width) * static_cast<double>(uv.u_scale))));
  const uint32_t effHeight = std::max<uint32_t>(
      1u, static_cast<uint32_t>(std::lround(static_cast<double>(height) * static_cast<double>(uv.v_scale))));
  const uint32_t targetW = static_cast<uint32_t>(target.width);
  const uint32_t targetH = static_cast<uint32_t>(target.height);
  const ShaderConversion conversion = ConversionOf(frame, static_cast<uint32_t>(width), static_cast<uint32_t>(height));
  rdx_present::Scaler scaler = rdx_present::ChooseScaler(_filter.load(), effWidth, effHeight, targetW, targetH);
  // Degrade cleanly if an optional pipeline or intermediate texture is unavailable.
  if (scaler == rdx_present::Scaler::kSharp && (!_easu || !_rcas)) scaler = rdx_present::Scaler::kBilinear;
  if (scaler == rdx_present::Scaler::kLanczos2Rcas && (!_lanczos2Luma || !_rcas))
    scaler = _lanczos2 ? rdx_present::Scaler::kLanczos2 : rdx_present::Scaler::kBilinear;
  if (scaler == rdx_present::Scaler::kLanczos2 && !_lanczos2) scaler = rdx_present::Scaler::kBilinear;
  if (scaler == rdx_present::Scaler::kNearestRcas && !_nearestRcas) scaler = rdx_present::Scaler::kNearest;
  const bool needsIntermediate =
      scaler == rdx_present::Scaler::kSharp || scaler == rdx_present::Scaler::kLanczos2Rcas;
  const bool useIntermediate16 =
      tenBit && (scaler == rdx_present::Scaler::kSharp ? _easu16 != nil : _lanczos2Luma16 != nil);
  const MTLPixelFormat intermediateFormat = useIntermediate16 ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
  if (needsIntermediate) {
    _enlarged = [self intermediate:_enlarged width:target.width height:target.height format:intermediateFormat];
    if (!_enlarged) {
      scaler = (scaler == rdx_present::Scaler::kLanczos2Rcas && _lanczos2) ? rdx_present::Scaler::kLanczos2
                                                                           : rdx_present::Scaler::kBilinear;
    }
  }
  id<MTLTexture> lumaTex = CVMetalTextureGetTexture(luma);
  id<MTLTexture> chromaTex = CVMetalTextureGetTexture(chroma);
  const size_t chromaWidth = CVPixelBufferGetWidthOfPlane(frame, 1);
  const size_t chromaHeight = CVPixelBufferGetHeightOfPlane(frame, 1);
  const uint32_t effChromaW = std::max<uint32_t>(
      1u, static_cast<uint32_t>(std::lround(static_cast<double>(chromaWidth) * static_cast<double>(uv.u_scale))));
  const uint32_t effChromaH = std::max<uint32_t>(
      1u, static_cast<uint32_t>(std::lround(static_cast<double>(chromaHeight) * static_cast<double>(uv.v_scale))));
  uint32_t lumaMipLevel = 0;
  uint32_t chromaMipLevel = 0;
  if (scaler == rdx_present::Scaler::kBilinear || scaler == rdx_present::Scaler::kLanczos2 ||
      scaler == rdx_present::Scaler::kLanczos2Rcas) {
    lumaMipLevel = rdx_present::ChooseMipLevel(effWidth, effHeight, targetW, targetH);
    chromaMipLevel = rdx_present::ChooseMipLevel(effChromaW, effChromaH, targetW, targetH);
  }
  const auto prepareMip = [&](id<MTLTexture> __strong& cache, size_t w, size_t h, MTLPixelFormat fmt,
                              uint32_t& level) {
    if (level == 0) {
      cache = nil;
      return;
    }
    cache = [self mipmapped:cache width:w height:h format:fmt];
    if (cache && cache.mipmapLevelCount > 1) {
      level = std::min<uint32_t>(level, static_cast<uint32_t>(cache.mipmapLevelCount - 1));
    } else {
      cache = nil;
      level = 0;
    }
  };
  prepareMip(_lumaMip, width, height, lumaFormat, lumaMipLevel);
  prepareMip(_chromaMip, chromaWidth, chromaHeight, chromaFormat, chromaMipLevel);
  if (lumaMipLevel > 0 || chromaMipLevel > 0) {
    id<MTLBlitCommandEncoder> blit = [commands blitCommandEncoder];
    if (lumaMipLevel > 0) {
      [blit copyFromTexture:lumaTex sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0)
                 sourceSize:MTLSizeMake(width, height, 1) toTexture:_lumaMip destinationSlice:0 destinationLevel:0
          destinationOrigin:MTLOriginMake(0, 0, 0)];
      [blit generateMipmapsForTexture:_lumaMip];
    }
    if (chromaMipLevel > 0) {
      [blit copyFromTexture:chromaTex sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0)
                 sourceSize:MTLSizeMake(chromaWidth, chromaHeight, 1) toTexture:_chromaMip destinationSlice:0
           destinationLevel:0 destinationOrigin:MTLOriginMake(0, 0, 0)];
      [blit generateMipmapsForTexture:_chromaMip];
    }
    [blit endEncoding];
  }
  id<MTLTexture> sampleLuma = lumaMipLevel > 0 ? _lumaMip : lumaTex;
  id<MTLTexture> sampleChroma = chromaMipLevel > 0 ? _chromaMip : chromaTex;
  id<MTLSamplerState> scaledChromaSampler = chromaMipLevel > 0 ? _linearMip : _linear;
  const struct {
    uint32_t mip_level;
    float black, gain, padding;
  } lanczos = {lumaMipLevel, conversion.offset[0], conversion.r[0], 0.0f};
  const auto encodeRcasPass = [&](id<MTLTexture> chromaIn, id<MTLSamplerState> chromaSampler, float attenuation) {
    EncodePass(commands, target, _rcas, uv, ^(id<MTLRenderCommandEncoder> encoder) {
      [encoder setFragmentTexture:_enlarged atIndex:0];
      [encoder setFragmentTexture:chromaIn atIndex:1];
      [encoder setFragmentSamplerState:chromaSampler atIndex:0];
      [encoder setFragmentBytes:&conversion length:sizeof(conversion) atIndex:0];
      [encoder setFragmentBytes:&attenuation length:sizeof(attenuation) atIndex:1];
    });
  };
  if (scaler == rdx_present::Scaler::kSharp) {
    const struct {
      float origin[2];
      float ratio[2];
      int32_t source_max[2];
      float black, gain;
    } upscale = {{uv.u0 * static_cast<float>(width), uv.v0 * static_cast<float>(height)},
                 {uv.u_scale * static_cast<float>(width) / static_cast<float>(target.width),
                  uv.v_scale * static_cast<float>(height) / static_cast<float>(target.height)},
                 {static_cast<int32_t>(width) - 1, static_cast<int32_t>(height) - 1}, conversion.offset[0], conversion.r[0]};
    EncodePass(commands, _enlarged, useIntermediate16 ? _easu16 : _easu, uv, ^(id<MTLRenderCommandEncoder> encoder) {
      [encoder setFragmentTexture:lumaTex atIndex:0];
      [encoder setFragmentBytes:&upscale length:sizeof(upscale) atIndex:0];
    });
    // RCAS_SHARPNESS is in stops: each one halves the sharpening.
    encodeRcasPass(chromaTex, _linear, std::exp2(-rdx_present::kRcasSharpness));
  } else if (scaler == rdx_present::Scaler::kLanczos2Rcas) {
    EncodePass(commands, _enlarged, useIntermediate16 ? _lanczos2Luma16 : _lanczos2Luma, uv,
               ^(id<MTLRenderCommandEncoder> encoder) {
      [encoder setFragmentTexture:sampleLuma atIndex:0];
      [encoder setFragmentBytes:&lanczos length:sizeof(lanczos) atIndex:0];
    });
    encodeRcasPass(sampleChroma, scaledChromaSampler, rdx_present::kSharpRcasAttenuation);
  } else if (scaler == rdx_present::Scaler::kLanczos2) {
    EncodePass(commands, target, _lanczos2, uv, ^(id<MTLRenderCommandEncoder> encoder) {
      [encoder setFragmentTexture:sampleLuma atIndex:0];
      [encoder setFragmentTexture:sampleChroma atIndex:1];
      [encoder setFragmentSamplerState:scaledChromaSampler atIndex:0];
      [encoder setFragmentBytes:&conversion length:sizeof(conversion) atIndex:0];
      [encoder setFragmentBytes:&lanczos length:sizeof(lanczos) atIndex:1];
    });
  } else if (scaler == rdx_present::Scaler::kNearestRcas) {
    const float attenuation = rdx_present::kSharpRcasAttenuation;
    id<MTLSamplerState> chromaSampler = is444 ? _nearest : _linear;
    EncodePass(commands, target, _nearestRcas, uv, ^(id<MTLRenderCommandEncoder> encoder) {
      [encoder setFragmentTexture:lumaTex atIndex:0];
      [encoder setFragmentTexture:chromaTex atIndex:1];
      [encoder setFragmentSamplerState:chromaSampler atIndex:0];
      [encoder setFragmentBytes:&conversion length:sizeof(conversion) atIndex:0];
      [encoder setFragmentBytes:&attenuation length:sizeof(attenuation) atIndex:1];
    });
  } else {
    id<MTLSamplerState> lumaSampler =
        scaler == rdx_present::Scaler::kNearest ? _nearest : (lumaMipLevel > 0 ? _linearMip : _linear);
    // 4:4:4 chroma matches luma 1:1, so at 1:1 (kNearest) use nearest chroma too for crisp coloured text.
    id<MTLSamplerState> chromaSampler =
        (scaler == rdx_present::Scaler::kNearest && is444) ? _nearest : scaledChromaSampler;
    EncodePass(commands, target, _pipeline, uv, ^(id<MTLRenderCommandEncoder> encoder) {
      [encoder setFragmentTexture:sampleLuma atIndex:0];
      [encoder setFragmentTexture:sampleChroma atIndex:1];
      [encoder setFragmentSamplerState:lumaSampler atIndex:0];
      [encoder setFragmentSamplerState:chromaSampler atIndex:1];
      [encoder setFragmentBytes:&conversion length:sizeof(conversion) atIndex:0];
    });
  }
  // The textures go back to the cache when the GPU is done, which can be after the stack is gone.
  CVMetalTextureCacheRef textures = _textures;
  CFRetain(textures);
  [commands addCompletedHandler:^(id<MTLCommandBuffer> done) {
    CFRelease(luma);
    CFRelease(chroma);
    CFRelease(textures);
    if (extraCompleted) extraCompleted(done);
  }];
  return commands;
}

- (BOOL)draw:(CVPixelBufferRef)frame drawable:(id<CAMetalDrawable>)drawable
    presented:(void (^)(CFTimeInterval at))presented completed:(void (^)(void))completed {
#if TARGET_OS_SIMULATOR
  id<MTLCommandBuffer> commands = [self encode:frame into:drawable.texture completed:^(id<MTLCommandBuffer> done) {
    const bool ran = done.status == MTLCommandBufferStatusCompleted;
    if (presented) presented(!ran ? 0 : done.GPUEndTime > 0 ? done.GPUEndTime : CACurrentMediaTime());
    if (completed) completed();
  }];
  if (!commands) return NO;
#else
  id<MTLCommandBuffer> commands = [self encode:frame into:drawable.texture completed:^(id<MTLCommandBuffer>) {
    if (completed) completed();
  }];
  if (!commands) return NO;
  [drawable addPresentedHandler:^(id<MTLDrawable> shown) {
    if (presented) presented(shown.presentedTime);
  }];
#endif
  [commands presentDrawable:drawable];
  [commands commit];
  if (void (^drawn)(void) = _layer.drawn) drawn();
  return YES;
}
@end

namespace {

struct DecodePool;

struct DecodeSlot {
  std::shared_ptr<DecodePool> pool;
  std::vector<uint8_t> bytes;
  std::atomic<bool> delivered{false};
  std::atomic<uint32_t> refs{0};
};

struct DecodePool : std::enable_shared_from_this<DecodePool> {
  static constexpr size_t kMaxSlots = 8;
  os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
  std::vector<std::unique_ptr<DecodeSlot>> free_slots;

  DecodePool() { free_slots.reserve(kMaxSlots); }

  DecodeSlot* Acquire(std::vector<uint8_t>&& avcc) {
    std::unique_ptr<DecodeSlot> slot;
    os_unfair_lock_lock(&lock);
    if (!free_slots.empty()) {
      slot = std::move(free_slots.back());
      free_slots.pop_back();
    }
    os_unfair_lock_unlock(&lock);
    if (!slot) slot = std::make_unique<DecodeSlot>();
    slot->pool = shared_from_this();
    slot->bytes = std::move(avcc);
    slot->delivered.store(false, std::memory_order_relaxed);
    slot->refs.store(1, std::memory_order_relaxed);
    return slot.release();
  }

  void ReleaseSlot(DecodeSlot* slot) {
    if (slot->refs.fetch_sub(1, std::memory_order_acq_rel) != 1) return;
    std::shared_ptr<DecodePool> keep = std::move(slot->pool);
    std::vector<uint8_t>().swap(slot->bytes);
    std::unique_ptr<DecodeSlot> owned(slot);
    os_unfair_lock_lock(&lock);
    if (free_slots.size() < kMaxSlots) {
      free_slots.push_back(std::move(owned));
    }
    os_unfair_lock_unlock(&lock);
  }
};

struct SlotRef {
  DecodeSlot* ptr = nullptr;

  SlotRef() = default;
  explicit SlotRef(DecodeSlot* slot) : ptr(slot) {}
  SlotRef(const SlotRef& other) : ptr(other.ptr) {
    if (ptr) ptr->refs.fetch_add(1, std::memory_order_relaxed);
  }
  SlotRef(SlotRef&& other) noexcept : ptr(other.ptr) { other.ptr = nullptr; }
  SlotRef& operator=(const SlotRef& other) {
    if (this != &other) {
      if (other.ptr) other.ptr->refs.fetch_add(1, std::memory_order_relaxed);
      Reset();
      ptr = other.ptr;
    }
    return *this;
  }
  SlotRef& operator=(SlotRef&& other) noexcept {
    if (this != &other) {
      Reset();
      ptr = other.ptr;
      other.ptr = nullptr;
    }
    return *this;
  }
  ~SlotRef() { Reset(); }

  void Reset() {
    if (ptr) {
      DecodeSlot* slot = ptr;
      ptr = nullptr;
      slot->pool->ReleaseSlot(slot);
    }
  }
};

void FreeDecodeSlotBlock(void* refcon, void*, size_t) {
  auto* slot = static_cast<DecodeSlot*>(refcon);
  slot->pool->ReleaseSlot(slot);
}

constexpr long kMaxInFlightDecodes = 3;

}  // namespace

@implementation RDXDecoder {
  VTDecompressionSessionRef _session;
  rdx_present::DecoderSession _decoderSession;
  CMVideoFormatDescriptionRef _format;
  dispatch_semaphore_t _inFlight;
  std::shared_ptr<DecodePool> _decodePool;
}

- (instancetype)init {
  if (!(self = [super init])) return nil;
  _inFlight = dispatch_semaphore_create(kMaxInFlightDecodes);
  if (!_inFlight) return nil;
  _decodePool = std::make_shared<DecodePool>();
  return self;
}

- (void)dealloc { [self releaseSession]; }

- (void)releaseSession {
  if (_session) {
    VTDecompressionSessionWaitForAsynchronousFrames(_session);
    VTDecompressionSessionInvalidate(_session);
    CFRelease(_session);
    _session = nullptr;
  }
  if (_format) { CFRelease(_format); _format = nullptr; }
}

// The host converts with BT.601 limited range. A stream without a VUI colour description is tagged so,
// the same default Chromium's WebRTC receiver uses, instead of leaving VideoToolbox to guess from frame size.
- (CMVideoFormatDescriptionRef)formatForSps:(const std::vector<uint8_t>&)sps pps:(const std::vector<uint8_t>&)pps
                                       info:(const rdx_h264::Sps&)info {
  const uint8_t* sets[2] = {sps.data(), pps.data()};
  const size_t sizes[2] = {sps.size(), pps.size()};
  CMVideoFormatDescriptionRef format = nullptr;
  if (CMVideoFormatDescriptionCreateFromH264ParameterSets(kCFAllocatorDefault, 2, sets, sizes, 4, &format) != noErr) return nullptr;
  if (info.has_colour) return format;
  return [self taggedBt601:format codec:kCMVideoCodecType_H264];
}

// HEVC's parameter sets, tagged as H.264's are when its SPS carries no colour description.
- (CMVideoFormatDescriptionRef)formatForHevcVps:(const std::vector<uint8_t>&)vps sps:(const std::vector<uint8_t>&)sps
                                            pps:(const std::vector<uint8_t>&)pps {
  const uint8_t* sets[3] = {vps.data(), sps.data(), pps.data()};
  const size_t sizes[3] = {vps.size(), sps.size(), pps.size()};
  CMVideoFormatDescriptionRef format = nullptr;
  if (CMVideoFormatDescriptionCreateFromHEVCParameterSets(kCFAllocatorDefault, 3, sets, sizes, 4, nullptr, &format) != noErr)
    return nullptr;
  if (CMFormatDescriptionGetExtension(format, kCMFormatDescriptionExtension_YCbCrMatrix)) return format;
  return [self taggedBt601:format codec:kCMVideoCodecType_HEVC];
}

// An AV1 key frame's format: its sequence header as the av1C decoder configuration record (AV1-ISOBMFF §2.3), which
// VideoToolbox opens its decoder from, and the colour its sequence header says. BT.709 matrix coefficients are tagged
// so; any other or no description is tagged BT.601 limited range, as H.264 and HEVC streams without one are.
- (CMVideoFormatDescriptionRef)formatForAv1SequenceHeader:(const std::vector<uint8_t>&)sequence
                                                     info:(const rdx_av1::SequenceHeader&)info {
  if (sequence.empty() || info.width == 0 || info.height == 0 || info.width > INT32_MAX || info.height > INT32_MAX)
    return nullptr;
  const std::vector<uint8_t> record = rdx_av1::ConfigRecord(info, sequence);
  const bool bt2020 = info.has_colour && info.matrix == 9;
  const bool bt709 = info.has_colour && info.matrix == 1;
  NSDictionary* extensions = @{
    (__bridge NSString*)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms:
        @{@"av1C": [NSData dataWithBytes:record.data() length:record.size()]},
    (__bridge NSString*)kCMFormatDescriptionExtension_YCbCrMatrix:
        bt2020 ? (__bridge NSString*)kCMFormatDescriptionYCbCrMatrix_ITU_R_2020
               : bt709 ? (__bridge NSString*)kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2
                       : (__bridge NSString*)kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4,
    (__bridge NSString*)kCMFormatDescriptionExtension_ColorPrimaries:
        bt2020 ? (__bridge NSString*)kCMFormatDescriptionColorPrimaries_ITU_R_2020
               : bt709 ? (__bridge NSString*)kCMFormatDescriptionColorPrimaries_ITU_R_709_2
                       : (__bridge NSString*)kCMFormatDescriptionColorPrimaries_SMPTE_C,
    (__bridge NSString*)kCMFormatDescriptionExtension_TransferFunction:
        (__bridge NSString*)kCMFormatDescriptionTransferFunction_ITU_R_709_2,
    (__bridge NSString*)kCMFormatDescriptionExtension_FullRangeVideo: @(info.full_range),
  };
  CMVideoFormatDescriptionRef format = nullptr;
  if (CMVideoFormatDescriptionCreate(kCFAllocatorDefault, rdx_present::kVideoCodecTypeAv1,
                                     static_cast<int32_t>(info.width), static_cast<int32_t>(info.height),
                                     (__bridge CFDictionaryRef)extensions, &format) != noErr)
    return nullptr;
  return format;
}

// `format` with the BT.601 limited-range description added; consumes `format`.
- (CMVideoFormatDescriptionRef)taggedBt601:(CMVideoFormatDescriptionRef)format codec:(CMVideoCodecType)codec {
  NSMutableDictionary* extensions = [(__bridge NSDictionary*)CMFormatDescriptionGetExtensions(format) mutableCopy] ?: [NSMutableDictionary new];
  extensions[(__bridge NSString*)kCMFormatDescriptionExtension_YCbCrMatrix] = (__bridge NSString*)kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4;
  extensions[(__bridge NSString*)kCMFormatDescriptionExtension_ColorPrimaries] = (__bridge NSString*)kCMFormatDescriptionColorPrimaries_SMPTE_C;
  extensions[(__bridge NSString*)kCMFormatDescriptionExtension_TransferFunction] = (__bridge NSString*)kCMFormatDescriptionTransferFunction_ITU_R_709_2;
  extensions[(__bridge NSString*)kCMFormatDescriptionExtension_FullRangeVideo] = @NO;
  const CMVideoDimensions dimensions = CMVideoFormatDescriptionGetDimensions(format);
  CMVideoFormatDescriptionRef tagged = nullptr;
  const OSStatus status = CMVideoFormatDescriptionCreate(kCFAllocatorDefault, codec, dimensions.width,
      dimensions.height, (__bridge CFDictionaryRef)extensions, &tagged);
  CFRelease(format);
  return status == noErr ? tagged : nullptr;
}

- (bool)openSps:(const std::vector<uint8_t>&)sps pps:(const std::vector<uint8_t>&)pps info:(const rdx_h264::Sps&)info {
  [self releaseSession];
  _format = [self formatForSps:sps pps:pps info:info];
  return _format && [self openSession];
}

- (bool)openHevcVps:(const std::vector<uint8_t>&)vps sps:(const std::vector<uint8_t>&)sps pps:(const std::vector<uint8_t>&)pps {
  [self releaseSession];
  _format = [self formatForHevcVps:vps sps:sps pps:pps];
  if (!_format) return false;
  const std::optional<rdx_hevc::Sps> parsed =
      sps.size() >= 3 ? rdx_hevc::ParseSps(rdx_h264::Nal{sps.data(), sps.size()}) : std::nullopt;
  const uint32_t chroma = parsed ? parsed->chroma_format_idc : 1u;
  const uint32_t bitDepth = parsed ? parsed->bit_depth : 8u;
  return [self openSessionWithChroma:chroma bitDepth:bitDepth];
}

- (bool)openAv1SequenceHeader:(const std::vector<uint8_t>&)sequence info:(const rdx_av1::SequenceHeader&)info {
  [self releaseSession];
  _format = [self formatForAv1SequenceHeader:sequence info:info];
  if (!_format) return false;
  const rdx_present::PixelFormatSpec spec = rdx_present::Av1PixelFormat(info);
  return [self openSessionWithChroma:spec.chroma bitDepth:spec.bit_depth];
}

// A session for `_format` (4:2:0 8-bit default).
- (bool)openSession {
  return [self openSessionWithChroma:1 bitDepth:8];
}

// A session for `_format`, choosing a biplanar Y'CbCr output pixel format that preserves the stream's chroma
// subsampling (4:2:0 or 4:4:4), bit depth (8 or 10), and range (video or full).
- (bool)openSessionWithChroma:(uint32_t)chroma bitDepth:(uint32_t)bitDepth {
  CFTypeRef full = CMFormatDescriptionGetExtension(_format, kCMFormatDescriptionExtension_FullRangeVideo);
  const bool fullRange = full && CFGetTypeID(full) == CFBooleanGetTypeID() && CFBooleanGetValue(static_cast<CFBooleanRef>(full));
  OSType candidates[3] = {};
  size_t candidateCount = 0;
  if (chroma == 3) {
    if (bitDepth > 8) {
      candidates[candidateCount++] = fullRange ? kFmtXf44 : kFmtX444;
      candidates[candidateCount++] = fullRange ? kFmt444f : kFmt444v;
      candidates[candidateCount++] = fullRange ? kFmt420f : kFmt420v;
    } else {
      candidates[candidateCount++] = fullRange ? kFmt444f : kFmt444v;
      candidates[candidateCount++] = fullRange ? kFmtXf44 : kFmtX444;
      candidates[candidateCount++] = fullRange ? kFmt420f : kFmt420v;
    }
  } else if (bitDepth > 8) {
    candidates[candidateCount++] = fullRange ? kFmtXf20 : kFmtX420;
    candidates[candidateCount++] = fullRange ? kFmt420f : kFmt420v;
  } else {
    candidates[candidateCount++] = fullRange ? kFmt420f : kFmt420v;
  }
#if TARGET_OS_OSX
  NSDictionary* decoder = @{(__bridge NSString*)kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: @YES};
#else
  // Only macOS has to be asked for its hardware decoder.
  NSDictionary* decoder = nil;
#endif
  OSStatus status = -1;
  for (size_t i = 0; i < candidateCount; ++i) {
    NSDictionary* output = @{
      (__bridge NSString*)kCVPixelBufferPixelFormatTypeKey: @(candidates[i]),
      (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey: @YES,
      (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{},
    };
    status = VTDecompressionSessionCreate(kCFAllocatorDefault, _format, (__bridge CFDictionaryRef)decoder,
                                          (__bridge CFDictionaryRef)output, nullptr, &_session);
    if (status == noErr && _session) break;
    _session = nullptr;
  }
  if (status != noErr || !_session) {
    _session = nullptr;
    return false;
  }
  VTSessionSetProperty(_session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
  ++_sessions;
  return true;
}

- (bool)prepareSps:(const std::vector<uint8_t>&)sps pps:(const std::vector<uint8_t>&)pps info:(const rdx_h264::Sps&)info {
  if (!sps.empty() && _decoderSession.NeedsOpen(sps, pps)) {
    if (![self openSps:sps pps:pps info:info]) {
      _decoderSession.Closed();
      return false;
    }
    _decoderSession.Opened(sps, pps);
  }
  return _session != nullptr;
}

- (bool)prepareHevcVps:(const std::vector<uint8_t>&)vps sps:(const std::vector<uint8_t>&)sps pps:(const std::vector<uint8_t>&)pps {
  if (!sps.empty() && _decoderSession.NeedsOpen(sps, pps, vps)) {
    if (![self openHevcVps:vps sps:sps pps:pps]) {
      _decoderSession.Closed();
      return false;
    }
    _decoderSession.Opened(sps, pps, vps);
  }
  return _session != nullptr;
}

- (bool)prepareAv1SequenceHeader:(const std::vector<uint8_t>&)sequence info:(const rdx_av1::SequenceHeader&)info {
  // The sequence header OBU stands for the parameter sets; an H.264 or HEVC session never had one like it.
  if (!sequence.empty() && _decoderSession.NeedsOpen(sequence, {})) {
    if (![self openAv1SequenceHeader:sequence info:info]) {
      _decoderSession.Closed();
      return false;
    }
    _decoderSession.Opened(sequence, {});
  }
  return _session != nullptr;
}

- (void)sessionFailed { _decoderSession.Failed(); }

- (bool)decode:(std::vector<uint8_t>&&)avcc output:(void (^)(OSStatus status, CVImageBufferRef image))output {
  if (!_session || avcc.empty() || !_decodePool) return false;
  SlotRef slot(_decodePool->Acquire(std::move(avcc)));
  slot.ptr->refs.fetch_add(1, std::memory_order_relaxed);
  CMBlockBufferCustomBlockSource source = {
      kCMBlockBufferCustomBlockSourceVersion,
      nullptr,
      FreeDecodeSlotBlock,
      slot.ptr,
  };
  CMBlockBufferRef block = nullptr;
  if (CMBlockBufferCreateWithMemoryBlock(kCFAllocatorDefault, slot.ptr->bytes.data(), slot.ptr->bytes.size(),
                                         kCFAllocatorNull, &source, 0, slot.ptr->bytes.size(), 0, &block) != noErr) {
    if (block) CFRelease(block);
    else slot.ptr->pool->ReleaseSlot(slot.ptr);
    return false;
  }
  CMSampleBufferRef sample = nullptr;
  const size_t sample_size = slot.ptr->bytes.size();
  const OSStatus created = CMSampleBufferCreateReady(kCFAllocatorDefault, block, _format, 1, 0, nullptr, 1, &sample_size, &sample);
  CFRelease(block);
  if (created != noErr) return false;
  dispatch_semaphore_wait(_inFlight, DISPATCH_TIME_FOREVER);
  dispatch_semaphore_t inFlight = _inFlight;
  VTDecodeInfoFlags info = 0;
  const OSStatus status = VTDecompressionSessionDecodeFrameWithOutputHandler(
      _session, sample, kVTDecodeFrame_EnableAsynchronousDecompression, &info,
      ^(OSStatus result, VTDecodeInfoFlags, CVImageBufferRef image, CMTime, CMTime) {
        if (!slot.ptr->delivered.exchange(true, std::memory_order_acq_rel)) {
          output(result, image);
          dispatch_semaphore_signal(inFlight);
        }
      });
  CFRelease(sample);
  if (status != noErr && !slot.ptr->delivered.exchange(true, std::memory_order_acq_rel)) {
    output(status, nullptr);
    dispatch_semaphore_signal(inFlight);
  }
  return true;
}
@end
