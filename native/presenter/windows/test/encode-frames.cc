// Writes a Direct media frame directory (docs/direct.md §13.8) with Media Foundation's H.264 encoder, for the
// Windows harness when no directory from the macOS encoder probe is at hand. The workload is synthetic text and
// motion: rows of glyph-like blocks that change, a scrolling band, and a moving square. The encoder runs in low-latency
// mode without B-frames; key frames come at the start and every --gop frames so a replay can resync.
// Usage: encode-frames.exe --out DIR [--frames 1200] [--width 1280] [--height 800] [--fps 60] [--gop 120] [--kbps 20000]
#include <windows.h>

#include <codecapi.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <wmcodecdsp.h>
#include <wrl/client.h>

#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <string>
#include <vector>

using Microsoft::WRL::ComPtr;

namespace {

struct Options {
  std::wstring out;
  uint32_t frames = 1200, width = 1280, height = 800, fps = 60, gop = 120, kbps = 20000;
};

bool Parse(int argc, wchar_t** argv, Options& options) {
  for (int i = 1; i + 1 < argc; i += 2) {
    const std::wstring key = argv[i];
    const std::wstring value = argv[i + 1];
    const uint32_t number = static_cast<uint32_t>(wcstoul(value.c_str(), nullptr, 10));
    if (key == L"--out") options.out = value;
    else if (key == L"--frames") options.frames = number;
    else if (key == L"--width") options.width = number & ~1u;
    else if (key == L"--height") options.height = number & ~1u;
    else if (key == L"--fps") options.fps = number;
    else if (key == L"--gop") options.gop = number;
    else if (key == L"--kbps") options.kbps = number;
    else return false;
  }
  return !options.out.empty() && options.frames && options.width >= 64 && options.height >= 64 && options.fps && options.gop;
}

// BT.709 limited-range luma and chroma of an sRGB colour.
void ToYuv(uint8_t r, uint8_t g, uint8_t b, uint8_t& y, uint8_t& u, uint8_t& v) {
  const double yf = 0.2126 * r + 0.7152 * g + 0.0722 * b;
  y = static_cast<uint8_t>(16 + yf * 219 / 255 + 0.5);
  u = static_cast<uint8_t>(std::clamp(128 + (b - yf) / 1.8556 * 224 / 255, 16.0, 240.0));
  v = static_cast<uint8_t>(std::clamp(128 + (r - yf) / 1.5748 * 224 / 255, 16.0, 240.0));
}

// Draws frame `index` into an NV12 image.
void Draw(uint32_t index, uint32_t width, uint32_t height, std::vector<uint8_t>& nv12) {
  nv12.assign(size_t{width} * height * 3 / 2, 0);
  uint8_t* luma = nv12.data();
  uint8_t* chroma = nv12.data() + size_t{width} * height;
  auto fill = [&](int x0, int y0, int w, int h, uint8_t r, uint8_t g, uint8_t b) {
    uint8_t y, u, v;
    ToYuv(r, g, b, y, u, v);
    const int x1 = std::min<int>(width, x0 + w), y1 = std::min<int>(height, y0 + h);
    x0 = std::max(0, x0);
    y0 = std::max(0, y0);
    for (int row = y0; row < y1; ++row) memset(luma + size_t(row) * width + x0, y, std::max(0, x1 - x0));
    for (int row = y0 / 2; row < (y1 + 1) / 2; ++row)
      for (int col = x0 / 2; col < (x1 + 1) / 2; ++col) {
        chroma[size_t(row) * width + col * 2] = u;
        chroma[size_t(row) * width + col * 2 + 1] = v;
      }
  };
  fill(0, 0, width, height, 250, 250, 250);
  // Text: rows of glyph-sized blocks whose pattern changes on a few rows each frame, like typing and a clock.
  const int glyph_w = 7, glyph_h = 12, advance = 9, line = 18;
  for (int row = 0; row * line + 40 < int(height) - 120; ++row) {
    for (int col = 0; col * advance + 20 < int(width) - 20; ++col) {
      uint32_t seed = uint32_t(row) * 7919u + uint32_t(col) * 104729u;
      if (row % 7 == int(index / 30) % 7) seed += index;
      seed ^= seed >> 13;
      seed *= 0x5bd1e995u;
      if ((seed >> 7) % 5 == 0) continue;  // spaces
      const int x = 20 + col * advance, y = 40 + row * line;
      fill(x, y + int(seed % 3), glyph_w - int(seed % 2), glyph_h - int(seed % 4), 20, 20, 30);
    }
  }
  // A scrolling band and a moving square.
  const int band = int(index * 4 % height);
  fill(0, band, width, 24, 40, 90, 200);
  const int square = 120;
  fill(int(index * 7 % (width - square)), int(height) - 110, square, 90, 220, 60, 40);
}

HRESULT SetBool(ICodecAPI* codec, const GUID& key, bool value) {
  VARIANT variant;
  VariantInit(&variant);
  variant.vt = VT_BOOL;
  variant.boolVal = value ? VARIANT_TRUE : VARIANT_FALSE;
  return codec->SetValue(&key, &variant);
}

HRESULT SetUint(ICodecAPI* codec, const GUID& key, uint32_t value) {
  VARIANT variant;
  VariantInit(&variant);
  variant.vt = VT_UI4;
  variant.ulVal = value;
  return codec->SetValue(&key, &variant);
}

bool HasIdr(const std::vector<uint8_t>& unit) {
  for (size_t i = 0; i + 4 < unit.size(); ++i)
    if (unit[i] == 0 && unit[i + 1] == 0 && unit[i + 2] == 1 && (unit[i + 3] & 0x1f) == 5) return true;
  return false;
}

bool HasSps(const std::vector<uint8_t>& unit) {
  for (size_t i = 0; i + 4 < unit.size(); ++i)
    if (unit[i] == 0 && unit[i + 1] == 0 && unit[i + 2] == 1 && (unit[i + 3] & 0x1f) == 7) return true;
  return false;
}

// Rewrites 3-byte start codes as 4-byte ones (docs/direct.md §5.10).
std::vector<uint8_t> FourByteStartCodes(const std::vector<uint8_t>& unit) {
  std::vector<uint8_t> out;
  out.reserve(unit.size() + 16);
  for (size_t i = 0; i < unit.size();) {
    if (i + 3 <= unit.size() && unit[i] == 0 && unit[i + 1] == 0 && unit[i + 2] == 1) {
      if (out.size() < 1 || out.back() != 0) out.push_back(0);
      out.insert(out.end(), {0, 0, 1});
      i += 3;
    } else {
      out.push_back(unit[i++]);
    }
  }
  return out;
}

int Run(const Options& options) {
  ComPtr<IMFTransform> encoder;
  HRESULT hr = CoCreateInstance(CLSID_CMSH264EncoderMFT, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&encoder));
  if (FAILED(hr)) return fprintf(stderr, "H.264 encoder MFT unavailable: 0x%08lx\n", hr), 1;
  ComPtr<IMFMediaType> output, input;
  MFCreateMediaType(&output);
  output->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
  output->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
  output->SetUINT32(MF_MT_AVG_BITRATE, options.kbps * 1000);
  output->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
  output->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base);
  MFSetAttributeSize(output.Get(), MF_MT_FRAME_SIZE, options.width, options.height);
  MFSetAttributeRatio(output.Get(), MF_MT_FRAME_RATE, options.fps, 1);
  MFSetAttributeRatio(output.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
  output->SetUINT32(MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709);
  output->SetUINT32(MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709);
  output->SetUINT32(MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709);
  output->SetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235);
  if (FAILED(hr = encoder->SetOutputType(0, output.Get(), 0))) return fprintf(stderr, "SetOutputType 0x%08lx\n", hr), 1;
  MFCreateMediaType(&input);
  input->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
  input->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
  input->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
  MFSetAttributeSize(input.Get(), MF_MT_FRAME_SIZE, options.width, options.height);
  MFSetAttributeRatio(input.Get(), MF_MT_FRAME_RATE, options.fps, 1);
  if (FAILED(hr = encoder->SetInputType(0, input.Get(), 0))) return fprintf(stderr, "SetInputType 0x%08lx\n", hr), 1;
  ComPtr<ICodecAPI> codec;
  if (SUCCEEDED(encoder.As(&codec))) {
    SetBool(codec.Get(), CODECAPI_AVLowLatencyMode, true);
    SetUint(codec.Get(), CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    SetUint(codec.Get(), CODECAPI_AVEncMPVGOPSize, options.gop);
    SetUint(codec.Get(), CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR);
    SetUint(codec.Get(), CODECAPI_AVEncCommonMeanBitRate, options.kbps * 1000);
  }
  std::vector<uint8_t> sequence_header;
  ComPtr<IMFMediaType> current;
  if (SUCCEEDED(encoder->GetOutputCurrentType(0, &current))) {
    UINT32 size = 0;
    if (SUCCEEDED(current->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) && size) {
      sequence_header.resize(size);
      current->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, sequence_header.data(), size, nullptr);
    }
  }
  encoder->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
  encoder->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
  std::filesystem::create_directories(options.out);
  std::string manifest = "{\"schema_version\": 1, \"codec\": \"h264\", \"frames\": [";
  const int64_t frame_100ns = 10'000'000 / options.fps;
  uint32_t written = 0, keys = 0;
  uint64_t bytes = 0;
  std::vector<uint8_t> image;
  MFT_OUTPUT_STREAM_INFO info{};
  encoder->GetOutputStreamInfo(0, &info);
  auto drain = [&]() -> HRESULT {
    for (;;) {
      ComPtr<IMFSample> sample;
      ComPtr<IMFMediaBuffer> buffer;
      if (!(info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES)) {
        MFCreateSample(&sample);
        MFCreateMemoryBuffer(std::max<DWORD>(info.cbSize, options.width * options.height * 2), &buffer);
        sample->AddBuffer(buffer.Get());
      }
      MFT_OUTPUT_DATA_BUFFER out{};
      out.pSample = sample.Get();
      DWORD status = 0;
      const HRESULT result = encoder->ProcessOutput(0, 1, &out, &status);
      if (out.pEvents) out.pEvents->Release();
      if (result == MF_E_TRANSFORM_NEED_MORE_INPUT) return S_OK;
      if (FAILED(result)) return result;
      ComPtr<IMFSample> produced;
      if (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) produced.Attach(out.pSample);
      else produced = sample;
      ComPtr<IMFMediaBuffer> contiguous;
      produced->ConvertToContiguousBuffer(&contiguous);
      BYTE* data = nullptr;
      DWORD length = 0;
      contiguous->Lock(&data, nullptr, &length);
      std::vector<uint8_t> unit(data, data + length);
      contiguous->Unlock();
      const bool key = HasIdr(unit);
      if (key && !HasSps(unit)) unit.insert(unit.begin(), sequence_header.begin(), sequence_header.end());
      unit = FourByteStartCodes(unit);
      char name[32];
      snprintf(name, sizeof name, "%06u.h264", written + 1);
      std::ofstream(std::filesystem::path(options.out) / name, std::ios::binary)
          .write(reinterpret_cast<const char*>(unit.data()), static_cast<std::streamsize>(unit.size()));
      char entry[192];
      snprintf(entry, sizeof entry, "%s{\"file\": \"%s\", \"key\": %s, \"capture_offset_us\": %llu, \"width\": %u, \"height\": %u}",
               written ? ", " : "", name, key ? "true" : "false",
               static_cast<unsigned long long>(uint64_t{written} * 1'000'000 / options.fps), options.width, options.height);
      manifest += entry;
      keys += key;
      bytes += unit.size();
      ++written;
    }
  };
  for (uint32_t index = 0; index < options.frames; ++index) {
    Draw(index, options.width, options.height, image);
    ComPtr<IMFMediaBuffer> buffer;
    MFCreateMemoryBuffer(static_cast<DWORD>(image.size()), &buffer);
    BYTE* data = nullptr;
    buffer->Lock(&data, nullptr, nullptr);
    memcpy(data, image.data(), image.size());
    buffer->Unlock();
    buffer->SetCurrentLength(static_cast<DWORD>(image.size()));
    ComPtr<IMFSample> sample;
    MFCreateSample(&sample);
    sample->AddBuffer(buffer.Get());
    sample->SetSampleTime(int64_t{index} * frame_100ns);
    sample->SetSampleDuration(frame_100ns);
    if (FAILED(hr = encoder->ProcessInput(0, sample.Get(), 0))) return fprintf(stderr, "ProcessInput 0x%08lx\n", hr), 1;
    if (FAILED(hr = drain())) return fprintf(stderr, "ProcessOutput 0x%08lx\n", hr), 1;
  }
  encoder->ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
  drain();
  manifest += "]}\n";
  std::ofstream(std::filesystem::path(options.out) / "manifest.json", std::ios::binary) << manifest;
  printf("{\"frames\": %u, \"key_frames\": %u, \"bytes\": %llu, \"width\": %u, \"height\": %u, \"fps\": %u}\n", written, keys,
         static_cast<unsigned long long>(bytes), options.width, options.height, options.fps);
  return written == options.frames ? 0 : 1;
}

}  // namespace

int wmain(int argc, wchar_t** argv) {
  Options options;
  if (!Parse(argc, argv, options)) {
    fprintf(stderr, "usage: encode-frames --out DIR [--frames N] [--width W] [--height H] [--fps N] [--gop N] [--kbps N]\n");
    return 2;
  }
  CoInitializeEx(nullptr, COINIT_MULTITHREADED);
  MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
  const int status = Run(options);
  MFShutdown();
  CoUninitialize();
  return status;
}
