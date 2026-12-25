// Harness support for the Direct media encoder: a synthetic BGRA texture source on the
// adapter that drives the primary display, and a Media Foundation H.264 decode check.
// Used by the encoder tests and the encoder probe; the host itself never calls these.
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
#include "mf_runtime.h"
#include <cstdint>
#include <memory>
#include <new>
#include <vector>

using Microsoft::WRL::ComPtr;

namespace {
enum : uint32_t { kOk = 0, kInvalid = 1, kUnavailable = 2, kBusy = 3, kFailed = 4 };
constexpr uint32_t kCellWidth = 8;
constexpr uint32_t kCellHeight = 16;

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

uint32_t mix(uint32_t value) {
    value ^= value >> 16;
    value *= 0x7feb352d;
    value ^= value >> 15;
    value *= 0x846ca68b;
    return value ^ (value >> 16);
}

// A glyph-like 5x9 dot pattern for character `code` inside an 8x16 cell.
bool glyph_dot(uint32_t code, uint32_t x, uint32_t y) {
    if (x < 1 || x > 5 || y < 3 || y > 11) return false;
    return (mix(code * 64 + (y - 3) * 5 + (x - 1)) & 3) == 0;
}

struct TestSource {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11Texture2D> texture;
    std::vector<uint32_t> pixels;
    uint32_t width = 0;
    uint32_t height = 0;
};

// Patterns: 0 a flat colour `argument` (0xRRGGBB); 1 a still page of text; 2 the same page
// with `argument` characters typed at the end of one line; 3 the page scrolled by `argument`
// pixels, so every pixel changes; 4 page `argument` of different text, which motion search
// cannot predict from the previous page; 5 the left half the colour `argument` (0xRRGGBB) and the
// right half its complement.
void paint(TestSource& source, uint32_t pattern, uint32_t argument) {
    const uint32_t columns = source.width / kCellWidth;
    for (uint32_t y = 0; y < source.height; ++y) {
        const uint32_t page_y = pattern == 3 ? y + argument : y;
        const uint32_t row = page_y / kCellHeight;
        for (uint32_t x = 0; x < source.width; ++x) {
            uint32_t colour = 0xffffffff;
            if (pattern == 0) {
                colour = 0xff000000 | argument;
            } else if (pattern == 5) {
                colour = 0xff000000 | ((x < source.width / 2 ? argument : ~argument) & 0x00ffffff);
            } else {
                const uint32_t column = x / kCellWidth;
                const bool typed_line = row == 10;
                const uint32_t line_length = typed_line ? 12 + (pattern == 2 ? argument : 0)
                                                        : 40 + mix(row) % (columns > 48 ? columns - 48 : 1);
                const uint32_t page = pattern == 4 ? argument * 7919 : 0;
                if (column < line_length &&
                    glyph_dot(page + row * 131 + column, x % kCellWidth, page_y % kCellHeight)) {
                    colour = 0xff202020;
                }
            }
            source.pixels[static_cast<size_t>(y) * source.width + x] = colour;
        }
    }
}
}

extern "C" uint32_t rdx_win_test_source_create(uint32_t width, uint32_t height, TestSource** out) {
    if (!out || width < 16 || height < 16 || width > 8192 || height > 8192) return kInvalid;
    *out = nullptr;
    std::unique_ptr<TestSource> source(new (std::nothrow) TestSource());
    if (!source) return kFailed;
    const ComPtr<IDXGIAdapter1> adapter = primary_adapter();
    if (!adapter) return kUnavailable;
    D3D_FEATURE_LEVEL level{};
    if (FAILED(D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                 D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, nullptr, 0,
                                 D3D11_SDK_VERSION, &source->device, &level, &source->context))) {
        return kUnavailable;
    }
    ComPtr<ID3D11Multithread> multithread;
    if (SUCCEEDED(source->device.As(&multithread))) multithread->SetMultithreadProtected(TRUE);
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    if (FAILED(source->device->CreateTexture2D(&desc, nullptr, &source->texture))) return kFailed;
    source->width = width;
    source->height = height;
    try {
        source->pixels.assign(static_cast<size_t>(width) * height, 0);
    } catch (...) {
        return kFailed;
    }
    *out = source.release();
    return kOk;
}

extern "C" uint32_t rdx_win_test_source_draw(TestSource* source, uint32_t pattern, uint32_t argument) {
    if (!source || pattern > 5) return kInvalid;
    paint(*source, pattern, argument);
    source->context->UpdateSubresource(source->texture.Get(), 0, nullptr, source->pixels.data(),
                                       source->width * 4, 0);
    return kOk;
}

// Borrowed; valid until the source is destroyed.
extern "C" ID3D11Texture2D* rdx_win_test_source_texture(TestSource* source) {
    return source ? source->texture.Get() : nullptr;
}

extern "C" void rdx_win_test_source_destroy(TestSource* source) { delete source; }

namespace {
// Create, use and destroy a decoder on one thread: it holds that thread's COM initialization.
struct Decoder {
    HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    ComPtr<IMFTransform> transform;
    bool output_set = false;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t stride = 0;
    // The rows of the luma plane in the decoder's buffer, the display height rounded up to whole
    // macroblocks; the interleaved chroma plane follows them.
    uint32_t plane_height = 0;
    std::vector<uint8_t> luma;
    // Interleaved Cb and Cr samples, one pair for each 2x2 block of the displayed picture.
    std::vector<uint8_t> chroma;
    HRESULT started = rdx_mf::Startup();
    ~Decoder() {
        transform.Reset();
        if (SUCCEEDED(started)) rdx_mf::Shutdown();
        if (SUCCEEDED(com)) CoUninitialize();
    }
};

HRESULT choose_output(Decoder& decoder) {
    for (DWORD index = 0;; ++index) {
        ComPtr<IMFMediaType> type;
        HRESULT result = decoder.transform->GetOutputAvailableType(0, index, &type);
        if (FAILED(result)) return result;
        GUID subtype{};
        if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) || subtype != MFVideoFormat_NV12) continue;
        result = decoder.transform->SetOutputType(0, type.Get(), 0);
        if (FAILED(result)) return result;
        UINT32 width = 0, height = 0;
        MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &width, &height);
        decoder.width = width;
        decoder.height = height;
        decoder.stride = MFGetAttributeUINT32(type.Get(), MF_MT_DEFAULT_STRIDE, width);
        decoder.plane_height = height;
        MFVideoArea aperture{};
        if (SUCCEEDED(type->GetBlob(MF_MT_MINIMUM_DISPLAY_APERTURE, reinterpret_cast<UINT8*>(&aperture),
                                    sizeof(aperture), nullptr))) {
            decoder.width = static_cast<uint32_t>(aperture.Area.cx);
            decoder.height = static_cast<uint32_t>(aperture.Area.cy);
        }
        decoder.output_set = true;
        return S_OK;
    }
}

// Drains decoded frames; returns how many came out.
HRESULT drain(Decoder& decoder, uint32_t& frames) {
    for (;;) {
        MFT_OUTPUT_STREAM_INFO info{};
        HRESULT result = decoder.transform->GetOutputStreamInfo(0, &info);
        if (FAILED(result)) return result;
        ComPtr<IMFSample> sample;
        ComPtr<IMFMediaBuffer> buffer;
        const bool provides = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) != 0;
        if (!provides) {
            result = rdx_mf::CreateSample(&sample);
            if (SUCCEEDED(result)) result = rdx_mf::CreateMemoryBuffer(info.cbSize, &buffer);
            if (SUCCEEDED(result)) result = sample->AddBuffer(buffer.Get());
            if (FAILED(result)) return result;
        }
        MFT_OUTPUT_DATA_BUFFER output{};
        output.pSample = sample.Get();
        DWORD status = 0;
        result = decoder.transform->ProcessOutput(0, 1, &output, &status);
        if (output.pEvents) output.pEvents->Release();
        if (provides && output.pSample) sample.Attach(output.pSample);
        if (result == MF_E_TRANSFORM_NEED_MORE_INPUT) return S_OK;
        if (result == MF_E_TRANSFORM_STREAM_CHANGE) {
            result = choose_output(decoder);
            if (FAILED(result)) return result;
            continue;
        }
        if (FAILED(result)) return result;
        ComPtr<IMFMediaBuffer> contiguous;
        BYTE* bytes = nullptr;
        DWORD length = 0;
        result = sample->ConvertToContiguousBuffer(&contiguous);
        if (SUCCEEDED(result)) result = contiguous->Lock(&bytes, nullptr, &length);
        if (FAILED(result)) return result;
        const size_t stride = decoder.stride ? decoder.stride : decoder.width;
        if (length >= stride * decoder.height) {
            decoder.luma.resize(static_cast<size_t>(decoder.width) * decoder.height);
            for (uint32_t row = 0; row < decoder.height; ++row) {
                memcpy(decoder.luma.data() + static_cast<size_t>(row) * decoder.width, bytes + row * stride,
                       decoder.width);
            }
        }
        const size_t chroma_offset = stride * decoder.plane_height;
        const uint32_t chroma_rows = decoder.height / 2;
        if (length >= chroma_offset + stride * chroma_rows) {
            decoder.chroma.resize(static_cast<size_t>(decoder.width) * chroma_rows);
            for (uint32_t row = 0; row < chroma_rows; ++row) {
                memcpy(decoder.chroma.data() + static_cast<size_t>(row) * decoder.width,
                       bytes + chroma_offset + row * stride, decoder.width);
            }
        }
        contiguous->Unlock();
        ++frames;
    }
}
}

extern "C" uint32_t rdx_win_decoder_create(Decoder** out) {
    if (!out) return kInvalid;
    *out = nullptr;
    std::unique_ptr<Decoder> decoder(new (std::nothrow) Decoder());
    if (!decoder || FAILED(decoder->started)) return kUnavailable;
    if (FAILED(CoCreateInstance(CLSID_CMSH264DecoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                                IID_PPV_ARGS(&decoder->transform)))) return kUnavailable;
    ComPtr<ICodecAPI> codec;
    if (SUCCEEDED(decoder->transform.As(&codec))) {
        VARIANT value;
        VariantInit(&value);
        value.vt = VT_UI4;
        value.ulVal = 1;
        codec->SetValue(&CODECAPI_AVLowLatencyMode, &value);
    }
    ComPtr<IMFMediaType> input;
    if (FAILED(rdx_mf::CreateMediaType(&input))) return kFailed;
    input->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    input->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
    if (FAILED(decoder->transform->SetInputType(0, input.Get(), 0))) return kFailed;
    choose_output(*decoder);
    decoder->transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    *out = decoder.release();
    return kOk;
}

// Decodes one Annex-B access unit; `frames` receives how many pictures came out, and
// `width` and `height` the displayed size once known.
extern "C" uint32_t rdx_win_decoder_decode(Decoder* decoder, const uint8_t* data, size_t length, int64_t time_us,
                                           uint32_t* frames, uint32_t* width, uint32_t* height) {
    if (!decoder || !data || !length || length > UINT32_MAX || !frames || !width || !height) return kInvalid;
    *frames = 0;
    ComPtr<IMFSample> sample;
    ComPtr<IMFMediaBuffer> buffer;
    BYTE* bytes = nullptr;
    HRESULT result = rdx_mf::CreateMemoryBuffer(static_cast<DWORD>(length), &buffer);
    if (SUCCEEDED(result)) result = buffer->Lock(&bytes, nullptr, nullptr);
    if (FAILED(result)) return kFailed;
    memcpy(bytes, data, length);
    buffer->Unlock();
    buffer->SetCurrentLength(static_cast<DWORD>(length));
    result = rdx_mf::CreateSample(&sample);
    if (SUCCEEDED(result)) result = sample->AddBuffer(buffer.Get());
    if (SUCCEEDED(result)) result = sample->SetSampleTime(time_us * 10);
    if (SUCCEEDED(result)) result = decoder->transform->ProcessInput(0, sample.Get(), 0);
    if (SUCCEEDED(result)) result = drain(*decoder, *frames);
    *width = decoder->width;
    *height = decoder->height;
    return SUCCEEDED(result) ? kOk : kFailed;
}

// Mean luma of the last decoded picture inside the given rectangle.
extern "C" uint32_t rdx_win_decoder_luma_mean(Decoder* decoder, uint32_t x, uint32_t y, uint32_t width,
                                              uint32_t height, double* mean) {
    if (!decoder || !mean || !width || !height) return kInvalid;
    if (decoder->luma.empty()) return kBusy;
    // Compared without adding, which could wrap.
    if (width > decoder->width || x > decoder->width - width) return kInvalid;
    if (height > decoder->height || y > decoder->height - height) return kInvalid;
    uint64_t sum = 0;
    for (uint32_t row = y; row < y + height; ++row) {
        for (uint32_t column = x; column < x + width; ++column) {
            sum += decoder->luma[static_cast<size_t>(row) * decoder->width + column];
        }
    }
    *mean = static_cast<double>(sum) / (static_cast<double>(width) * height);
    return kOk;
}

// Mean Cb and Cr of the last decoded picture inside the given rectangle of the displayed
// picture, whose edges are taken to even positions.
extern "C" uint32_t rdx_win_decoder_chroma_mean(Decoder* decoder, uint32_t x, uint32_t y, uint32_t width,
                                                uint32_t height, double* cb, double* cr) {
    if (!decoder || !cb || !cr || width < 2 || height < 2) return kInvalid;
    if (decoder->chroma.empty()) return kBusy;
    // Compared without adding, which could wrap.
    if (width > decoder->width || x > decoder->width - width) return kInvalid;
    if (height > decoder->height || y > decoder->height - height) return kInvalid;
    uint64_t sums[2] = {0, 0};
    uint64_t pairs = 0;
    for (uint32_t row = y / 2; row < (y + height) / 2; ++row) {
        for (uint32_t pair = x / 2; pair < (x + width) / 2; ++pair) {
            const size_t at = static_cast<size_t>(row) * decoder->width + pair * 2;
            sums[0] += decoder->chroma[at];
            sums[1] += decoder->chroma[at + 1];
            ++pairs;
        }
    }
    *cb = static_cast<double>(sums[0]) / static_cast<double>(pairs);
    *cr = static_cast<double>(sums[1]) / static_cast<double>(pairs);
    return kOk;
}

extern "C" void rdx_win_decoder_destroy(Decoder* decoder) { delete decoder; }
