#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <d3dcompiler.h>
#include <wrl/client.h>
#include <algorithm>
#include <cstdint>
#include <cstring>
#include <memory>
#include <new>
#include <vector>

using Microsoft::WRL::ComPtr;

#ifndef CURSOR_SUPPRESSED
#define CURSOR_SUPPRESSED 0x00000002
#endif

namespace {
constexpr uint32_t kMaxCursorPixels = 256;

struct OwnedIcon {
    HICON icon = nullptr;
    ~OwnedIcon() {
        if (icon) DestroyIcon(icon);
    }
};

struct IconBitmaps {
    ICONINFO info{};
    ~IconBitmaps() {
        if (info.hbmMask) DeleteObject(info.hbmMask);
        if (info.hbmColor) DeleteObject(info.hbmColor);
    }
};

struct Canvas {
    HDC dc = nullptr;
    HBITMAP bitmap = nullptr;
    HGDIOBJ original = nullptr;
    uint32_t* pixels = nullptr;

    ~Canvas() {
        if (original) SelectObject(dc, original);
        if (bitmap) DeleteObject(bitmap);
        if (dc) DeleteDC(dc);
    }

    // Draws the cursor over a solid background so its coverage can be measured.
    bool draw(HICON icon, uint32_t width, uint32_t height, uint32_t background) {
        dc = CreateCompatibleDC(nullptr);
        if (!dc) return false;
        BITMAPINFO info{};
        info.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
        info.bmiHeader.biWidth = static_cast<LONG>(width);
        info.bmiHeader.biHeight = -static_cast<LONG>(height);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        void* bits = nullptr;
        bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &bits, nullptr, 0);
        if (!bitmap || !bits) return false;
        original = SelectObject(dc, bitmap);
        if (!original || original == HGDI_ERROR) {
            original = nullptr;
            return false;
        }
        pixels = static_cast<uint32_t*>(bits);
        for (size_t index = 0; index < static_cast<size_t>(width) * height; ++index) pixels[index] = background;
        return DrawIconEx(dc, 0, 0, icon, static_cast<int>(width), static_cast<int>(height), 0, nullptr,
                          DI_NORMAL) &&
               GdiFlush();
    }
};

bool icon_size(const ICONINFO& info, uint32_t& width, uint32_t& height) {
    BITMAP bitmap{};
    if (info.hbmColor) {
        if (!GetObjectW(info.hbmColor, sizeof(bitmap), &bitmap)) return false;
        width = static_cast<uint32_t>(bitmap.bmWidth);
        height = static_cast<uint32_t>(bitmap.bmHeight);
    } else {
        // A monochrome cursor stacks its AND mask above its XOR mask.
        if (!info.hbmMask || !GetObjectW(info.hbmMask, sizeof(bitmap), &bitmap)) return false;
        width = static_cast<uint32_t>(bitmap.bmWidth);
        height = static_cast<uint32_t>(bitmap.bmHeight) / 2;
    }
    return width > 0 && height > 0 && width <= kMaxCursorPixels && height <= kMaxCursorPixels;
}

uint8_t channel(uint32_t pixel, int shift) { return static_cast<uint8_t>((pixel >> shift) & 0xff); }
}  // namespace

struct RdxCursorPointer {
    int32_t x;
    int32_t y;
    uint64_t handle;
    int32_t visible;
};

struct RdxCursorShape {
    uint32_t width;
    uint32_t height;
    uint32_t hotspot_x;
    uint32_t hotspot_y;
    uint32_t dpi;
};

extern "C" int rdx_cursor_pointer(RdxCursorPointer* out) {
    if (!out) return 0;
    CURSORINFO info{};
    info.cbSize = sizeof(info);
    if (!GetCursorInfo(&info)) return 0;
    out->x = info.ptScreenPos.x;
    out->y = info.ptScreenPos.y;
    out->handle = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(info.hCursor));
    out->visible = info.hCursor && (info.flags & CURSOR_SHOWING) && !(info.flags & CURSOR_SUPPRESSED) ? 1 : 0;
    return 1;
}

// Renders the cursor over black and over white and recovers straight-alpha BGRA from the
// difference, which handles color, alpha, and monochrome cursors alike. Pixels that invert
// the background (classic text cursors) come out opaque black, which reads on the light
// fields such cursors usually sit over.
extern "C" int rdx_cursor_shape(uint64_t handle, uint8_t* bgra, size_t capacity, RdxCursorShape* out) {
    if (!handle || !bgra || !out) return 0;
    OwnedIcon icon;
    icon.icon = CopyIcon(reinterpret_cast<HICON>(static_cast<uintptr_t>(handle)));
    if (!icon.icon) return 0;
    IconBitmaps bitmaps;
    if (!GetIconInfo(icon.icon, &bitmaps.info)) return 0;
    uint32_t width = 0;
    uint32_t height = 0;
    if (!icon_size(bitmaps.info, width, height)) return 0;
    const size_t count = static_cast<size_t>(width) * height;
    if (capacity < count * 4) return 0;
    Canvas black;
    Canvas white;
    if (!black.draw(icon.icon, width, height, 0x00000000) || !white.draw(icon.icon, width, height, 0x00ffffff)) {
        return 0;
    }
    for (size_t index = 0; index < count; ++index) {
        const uint32_t on_black = black.pixels[index];
        const uint32_t on_white = white.pixels[index];
        uint8_t* pixel = bgra + index * 4;
        int coverage = 0;
        bool inverted = false;
        for (int shift = 0; shift < 24; shift += 8) {
            const int difference = channel(on_white, shift) - channel(on_black, shift);
            if (difference < 0) inverted = true;
            coverage += 255 - difference;
        }
        if (inverted) {
            pixel[0] = pixel[1] = pixel[2] = 0;
            pixel[3] = 255;
            continue;
        }
        const int alpha = coverage / 3;
        pixel[3] = static_cast<uint8_t>(alpha);
        for (int index_channel = 0; index_channel < 3; ++index_channel) {
            const int premultiplied = channel(on_black, index_channel * 8);
            const int straight = alpha == 0 ? 0 : (premultiplied * 255 + alpha / 2) / alpha;
            pixel[index_channel] = static_cast<uint8_t>(straight > 255 ? 255 : straight);
        }
    }
    out->width = width;
    out->height = height;
    out->hotspot_x = bitmaps.info.xHotspot < width ? bitmaps.info.xHotspot : width - 1;
    out->hotspot_y = bitmaps.info.yHotspot < height ? bitmaps.info.yHotspot : height - 1;
    out->dpi = GetDpiForSystem();
    return 1;
}

// ---- Pointer drawing for the Direct picture ----
//
// Desktop duplication frames carry no pointer. A viewer that does not draw the pointer itself
// gets it drawn into the host's own copy of each frame, before the encoder converts it. The
// painter keeps the shape duplication reported and draws it with one pixel-shader pass over
// the pointer's rectangle; the shader reads the picture from a copy of that rectangle, so a
// colour shape is alpha-blended and an XOR shape is exact, whatever the render target is.

namespace {
// DXGI_OUTDUPL_POINTER_SHAPE_TYPE_*.
constexpr uint32_t kShapeMonochrome = 1;
constexpr uint32_t kShapeColor = 2;
constexpr uint32_t kShapeMaskedColor = 4;
constexpr uint32_t kMaxShapePixels = 256;

// How the shader reads a shape texel.
constexpr uint32_t kModeBlend = 0;  // straight alpha over the picture
constexpr uint32_t kModeMask = 1;   // alpha 0 replaces the picture, alpha 255 XORs it

const char kPainterShader[] = R"(
cbuffer Params : register(b0) { int2 clip; int2 origin; uint mode; uint3 unused; };
Texture2D<float4> under : register(t0);
Texture2D<float4> shape : register(t1);
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 corner = float2((id << 1) & 2, id & 2);
    return float4(corner * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 position : SV_Position) : SV_Target {
    int2 pixel = int2(position.xy);
    float4 screen = under.Load(int3(pixel - clip, 0));
    float4 cursor = shape.Load(int3(pixel - origin, 0));
    if (mode == 0) return float4(lerp(screen.rgb, cursor.rgb, cursor.a), screen.a);
    if (cursor.a < 0.5) return float4(cursor.rgb, screen.a);
    uint3 below = (uint3)round(screen.rgb * 255.0);
    uint3 mask = (uint3)round(cursor.rgb * 255.0);
    return float4(float3(below ^ mask) / 255.0, screen.a);
}
)";

struct PainterParams {
    int32_t clip_x, clip_y;
    int32_t origin_x, origin_y;
    uint32_t mode;
    uint32_t unused[3];
};

using CompileFunction = decltype(&D3DCompile);

// d3dcompiler_47.dll is resolved at run time, like Media Foundation, so a host on a system
// without it still starts and only goes without a drawn pointer.
CompileFunction compile_function() {
    static const CompileFunction resolved = []() -> CompileFunction {
        HMODULE module = LoadLibraryExW(L"d3dcompiler_47.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!module) return nullptr;
        return reinterpret_cast<CompileFunction>(reinterpret_cast<void*>(GetProcAddress(module, "D3DCompile")));
    }();
    return resolved;
}

bool compile_shader(CompileFunction compile, const char* entry, const char* target, ComPtr<ID3DBlob>& code) {
    ComPtr<ID3DBlob> errors;
    return SUCCEEDED(compile(kPainterShader, sizeof(kPainterShader) - 1, nullptr, nullptr, nullptr, entry,
                             target, D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &code, &errors));
}

// A shape as the shader reads it: tightly packed BGRA texels and their mode. A monochrome
// shape is an AND mask above an XOR mask; (screen AND a) XOR x, per pixel, is the same as the
// mask form: a = 0 replaces the picture with x (black or white), a = 1 XORs it with x.
bool expand_shape(uint32_t kind, uint32_t width, uint32_t height, uint32_t pitch, const uint8_t* bits,
                  size_t length, std::vector<uint8_t>& texels, uint32_t& texel_height, uint32_t& mode) {
    if (!bits || width < 1 || width > kMaxShapePixels) return false;
    if (kind == kShapeMonochrome) {
        if (height < 2 || height % 2 != 0 || height / 2 > kMaxShapePixels) return false;
        if (pitch < (width + 7) / 8 || length < static_cast<size_t>(pitch) * height) return false;
        texel_height = height / 2;
        texels.assign(static_cast<size_t>(width) * texel_height * 4, 0);
        for (uint32_t row = 0; row < texel_height; ++row) {
            const uint8_t* mask_and = bits + static_cast<size_t>(row) * pitch;
            const uint8_t* mask_xor = bits + static_cast<size_t>(row + texel_height) * pitch;
            for (uint32_t column = 0; column < width; ++column) {
                const uint8_t bit = static_cast<uint8_t>(0x80 >> (column % 8));
                const uint8_t color = (mask_xor[column / 8] & bit) ? 0xff : 0x00;
                uint8_t* texel = &texels[(static_cast<size_t>(row) * width + column) * 4];
                texel[0] = texel[1] = texel[2] = color;
                texel[3] = (mask_and[column / 8] & bit) ? 0xff : 0x00;
            }
        }
        mode = kModeMask;
        return true;
    }
    if (kind != kShapeColor && kind != kShapeMaskedColor) return false;
    if (height < 1 || height > kMaxShapePixels || pitch < width * 4 ||
        length < static_cast<size_t>(pitch) * height) return false;
    texel_height = height;
    texels.resize(static_cast<size_t>(width) * height * 4);
    for (uint32_t row = 0; row < height; ++row) {
        std::memcpy(&texels[static_cast<size_t>(row) * width * 4], bits + static_cast<size_t>(row) * pitch,
                    static_cast<size_t>(width) * 4);
    }
    mode = kind == kShapeColor ? kModeBlend : kModeMask;
    return true;
}

// Holds the device's immediate-context lock for a sequence of calls: the encoder shares the
// capture device and its context, and a draw must not interleave with its calls.
struct ContextLock {
    ID3D11Multithread* multithread;
    explicit ContextLock(ID3D11Multithread* lock) : multithread(lock) {
        if (multithread) multithread->Enter();
    }
    ~ContextLock() {
        if (multithread) multithread->Leave();
    }
};

struct Painter {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11Multithread> multithread;
    ComPtr<ID3D11VertexShader> vertex;
    ComPtr<ID3D11PixelShader> pixel;
    ComPtr<ID3D11Buffer> params;
    ComPtr<ID3D11RasterizerState> raster;
    ComPtr<ID3D11Texture2D> scratch;
    ComPtr<ID3D11ShaderResourceView> scratch_view;
    ComPtr<ID3D11Texture2D> shape;
    ComPtr<ID3D11ShaderResourceView> shape_view;
    uint32_t shape_width = 0;
    uint32_t shape_height = 0;
    uint32_t mode = kModeBlend;
    ComPtr<ID3D11Texture2D> target;
    ComPtr<ID3D11RenderTargetView> target_view;

    bool open(ID3D11Device* source) {
        device = source;
        device->GetImmediateContext(&context);
        device.As(&multithread);
        const CompileFunction compile = compile_function();
        ComPtr<ID3DBlob> vertex_code;
        ComPtr<ID3DBlob> pixel_code;
        if (!context || !compile || !compile_shader(compile, "vs", "vs_4_0", vertex_code) ||
            !compile_shader(compile, "ps", "ps_4_0", pixel_code) ||
            FAILED(device->CreateVertexShader(vertex_code->GetBufferPointer(), vertex_code->GetBufferSize(),
                                              nullptr, &vertex)) ||
            FAILED(device->CreatePixelShader(pixel_code->GetBufferPointer(), pixel_code->GetBufferSize(),
                                             nullptr, &pixel))) return false;
        D3D11_BUFFER_DESC buffer{};
        buffer.ByteWidth = sizeof(PainterParams);
        buffer.Usage = D3D11_USAGE_DYNAMIC;
        buffer.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        buffer.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
        D3D11_RASTERIZER_DESC raster_desc{};
        raster_desc.FillMode = D3D11_FILL_SOLID;
        raster_desc.CullMode = D3D11_CULL_NONE;
        raster_desc.DepthClipEnable = TRUE;
        D3D11_TEXTURE2D_DESC texture{};
        texture.Width = kMaxShapePixels;
        texture.Height = kMaxShapePixels;
        texture.MipLevels = 1;
        texture.ArraySize = 1;
        texture.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        texture.SampleDesc.Count = 1;
        texture.Usage = D3D11_USAGE_DEFAULT;
        texture.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        return SUCCEEDED(device->CreateBuffer(&buffer, nullptr, &params)) &&
               SUCCEEDED(device->CreateRasterizerState(&raster_desc, &raster)) &&
               SUCCEEDED(device->CreateTexture2D(&texture, nullptr, &scratch)) &&
               SUCCEEDED(device->CreateShaderResourceView(scratch.Get(), nullptr, &scratch_view));
    }

    bool set_shape(uint32_t kind, uint32_t width, uint32_t height, uint32_t pitch, const uint8_t* bits,
                   size_t length) {
        std::vector<uint8_t> texels;
        uint32_t texel_height = 0;
        uint32_t new_mode = kModeBlend;
        if (!expand_shape(kind, width, height, pitch, bits, length, texels, texel_height, new_mode)) return false;
        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = width;
        desc.Height = texel_height;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_IMMUTABLE;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        D3D11_SUBRESOURCE_DATA data{};
        data.pSysMem = texels.data();
        data.SysMemPitch = width * 4;
        ComPtr<ID3D11Texture2D> created;
        ComPtr<ID3D11ShaderResourceView> view;
        if (FAILED(device->CreateTexture2D(&desc, &data, &created)) ||
            FAILED(device->CreateShaderResourceView(created.Get(), nullptr, &view))) return false;
        shape = created;
        shape_view = view;
        shape_width = width;
        shape_height = texel_height;
        mode = new_mode;
        return true;
    }

    bool render_target(ID3D11Texture2D* texture) {
        if (target.Get() == texture && target_view) return true;
        ComPtr<ID3D11RenderTargetView> view;
        if (FAILED(device->CreateRenderTargetView(texture, nullptr, &view))) return false;
        target = texture;
        target_view = view;
        return true;
    }

    // 1 when drawn or when nothing of the shape is inside the target, 0 on failure.
    int draw(ID3D11Texture2D* texture, int32_t x, int32_t y) {
        if (!texture || !shape_view) return 0;
        D3D11_TEXTURE2D_DESC desc{};
        texture->GetDesc(&desc);
        const int64_t left = std::max<int64_t>(x, 0);
        const int64_t top = std::max<int64_t>(y, 0);
        const int64_t right = std::min<int64_t>(static_cast<int64_t>(x) + shape_width, desc.Width);
        const int64_t bottom = std::min<int64_t>(static_cast<int64_t>(y) + shape_height, desc.Height);
        if (right <= left || bottom <= top) return 1;
        ContextLock lock(multithread.Get());
        if (!render_target(texture)) return 0;
        D3D11_MAPPED_SUBRESOURCE mapped{};
        if (FAILED(context->Map(params.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped))) return 0;
        PainterParams values{};
        values.clip_x = static_cast<int32_t>(left);
        values.clip_y = static_cast<int32_t>(top);
        values.origin_x = x;
        values.origin_y = y;
        values.mode = mode;
        std::memcpy(mapped.pData, &values, sizeof(values));
        context->Unmap(params.Get(), 0);
        const D3D11_BOX region{static_cast<UINT>(left), static_cast<UINT>(top), 0, static_cast<UINT>(right),
                               static_cast<UINT>(bottom), 1};
        context->CopySubresourceRegion(scratch.Get(), 0, 0, 0, 0, texture, 0, &region);
        const D3D11_VIEWPORT viewport{static_cast<float>(left), static_cast<float>(top),
                                      static_cast<float>(right - left), static_cast<float>(bottom - top),
                                      0.0f, 1.0f};
        ID3D11ShaderResourceView* views[2] = {scratch_view.Get(), shape_view.Get()};
        ID3D11RenderTargetView* targets[1] = {target_view.Get()};
        context->OMSetRenderTargets(1, targets, nullptr);
        context->OMSetBlendState(nullptr, nullptr, 0xffffffff);
        context->RSSetState(raster.Get());
        context->RSSetViewports(1, &viewport);
        context->IASetInputLayout(nullptr);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->VSSetShader(vertex.Get(), nullptr, 0);
        context->PSSetShader(pixel.Get(), nullptr, 0);
        ID3D11Buffer* constants[1] = {params.Get()};
        context->PSSetConstantBuffers(0, 1, constants);
        context->PSSetShaderResources(0, 2, views);
        context->Draw(3, 0);
        ID3D11ShaderResourceView* none[2] = {nullptr, nullptr};
        context->PSSetShaderResources(0, 2, none);
        context->OMSetRenderTargets(0, nullptr, nullptr);
        return 1;
    }
};
}  // namespace

// A painter for textures of `device`, or null when the shaders cannot be made.
extern "C" void* rdx_pointer_painter_create(void* device) {
    if (!device) return nullptr;
    std::unique_ptr<Painter> painter(new (std::nothrow) Painter());
    if (!painter || !painter->open(static_cast<ID3D11Device*>(device))) return nullptr;
    return painter.release();
}

// Takes a duplication pointer shape (DXGI_OUTDUPL_POINTER_SHAPE_INFO's type, width, height
// and pitch with the shape buffer). 1 when it is now the shape to draw, 0 when it does not fit
// its type or the size limit; the previous shape then stays.
extern "C" int rdx_pointer_painter_set_shape(void* painter, uint32_t kind, uint32_t width, uint32_t height,
                                             uint32_t pitch, const uint8_t* bits, size_t length) {
    return painter && static_cast<Painter*>(painter)->set_shape(kind, width, height, pitch, bits, length) ? 1 : 0;
}

// Draws the shape with its top-left corner at (x, y) into `target`, a BGRA render-target
// texture of the painter's device. 1 when drawn (or nothing of it is inside the target), 0
// with no shape or on failure.
extern "C" int rdx_pointer_painter_draw(void* painter, void* target, int32_t x, int32_t y) {
    return painter ? static_cast<Painter*>(painter)->draw(static_cast<ID3D11Texture2D*>(target), x, y) : 0;
}

extern "C" void rdx_pointer_painter_destroy(void* painter) { delete static_cast<Painter*>(painter); }
