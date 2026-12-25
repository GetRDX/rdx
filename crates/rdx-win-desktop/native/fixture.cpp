#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d11.h>
#include <dwmapi.h>
#include <wrl/client.h>
#include <cstdint>
#include <cstring>

using Microsoft::WRL::ComPtr;

namespace {
struct Receipts {
    uint32_t key_down;
    uint32_t key_up;
    uint32_t moves;
    uint32_t button_down;
    uint32_t button_up;
    uint32_t wheel;
};

Receipts receipts{};
COLORREF color = RGB(255, 0, 0);
constexpr wchar_t class_name[] = L"RdxOwnedDesktopFixture";

LRESULT CALLBACK window_proc(HWND window, UINT message, WPARAM wparam, LPARAM lparam) {
    switch (message) {
        case WM_PAINT: {
            PAINTSTRUCT paint{};
            HDC dc = BeginPaint(window, &paint);
            RECT client{};
            GetClientRect(window, &client);
            HBRUSH brush = CreateSolidBrush(color);
            FillRect(dc, &client, brush);
            DeleteObject(brush);
            EndPaint(window, &paint);
            return 0;
        }
        case WM_KEYDOWN: case WM_SYSKEYDOWN: ++receipts.key_down; return 0;
        case WM_KEYUP: case WM_SYSKEYUP: ++receipts.key_up; return 0;
        case WM_MOUSEMOVE: ++receipts.moves; return 0;
        case WM_LBUTTONDOWN: ++receipts.button_down; return 0;
        case WM_LBUTTONUP: ++receipts.button_up; return 0;
        case WM_MOUSEWHEEL: case WM_MOUSEHWHEEL: ++receipts.wheel; return 0;
        default: return DefWindowProcW(window, message, wparam, lparam);
    }
}
}

extern "C" void* rdx_fixture_open() {
    receipts = {};
    color = RGB(255, 0, 0);
    WNDCLASSW klass{};
    klass.lpfnWndProc = window_proc;
    klass.hInstance = GetModuleHandleW(nullptr);
    klass.lpszClassName = class_name;
    RegisterClassW(&klass);
    HWND window = CreateWindowExW(0, class_name, L"RDX owned desktop test", WS_OVERLAPPEDWINDOW,
                                  80, 80, 480, 360, nullptr, nullptr, klass.hInstance, nullptr);
    if (!window) return nullptr;
    ShowWindow(window, SW_SHOW);
    UpdateWindow(window);
    SetForegroundWindow(window);
    return window;
}

extern "C" void rdx_fixture_close(void* handle) {
    HWND window = static_cast<HWND>(handle);
    if (IsWindow(window)) DestroyWindow(window);
}

extern "C" int rdx_fixture_is_foreground(void* handle) {
    return GetForegroundWindow() == static_cast<HWND>(handle) ? 1 : 0;
}

extern "C" void rdx_fixture_pump(uint32_t milliseconds) {
    const DWORD start = GetTickCount();
    MSG message{};
    do {
        while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        Sleep(5);
    } while (GetTickCount() - start < milliseconds);
}

extern "C" int rdx_fixture_center(void* handle, int32_t* x, int32_t* y) {
    HWND window = static_cast<HWND>(handle);
    if (!IsWindow(window) || !x || !y) return 0;
    RECT rect{};
    if (!GetClientRect(window, &rect)) return 0;
    POINT point{(rect.right - rect.left) / 2, (rect.bottom - rect.top) / 2};
    if (!ClientToScreen(window, &point)) return 0;
    *x = point.x;
    *y = point.y;
    return 1;
}

extern "C" int rdx_fixture_titlebar_point(void* handle, int32_t* x, int32_t* y) {
    HWND window = static_cast<HWND>(handle);
    if (!IsWindow(window) || !x || !y) return 0;
    RECT outer{};
    POINT client_top{0, 0};
    if (!GetWindowRect(window, &outer) || !ClientToScreen(window, &client_top) ||
        client_top.y <= outer.top + 1) return 0;
    *x = outer.left + (outer.right - outer.left) / 2;
    *y = outer.top + (client_top.y - outer.top) / 2;
    return 1;
}

extern "C" void rdx_fixture_blue(void* handle) {
    HWND window = static_cast<HWND>(handle);
    color = RGB(0, 0, 255);
    InvalidateRect(window, nullptr, FALSE);
    UpdateWindow(window);
}

// Keeps the window above every window that is not topmost, so a test that reads its colour
// from the screen sees it whichever window has the foreground.
extern "C" void rdx_fixture_raise(void* handle) {
    SetWindowPos(static_cast<HWND>(handle), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
}

// Switches the window between red and blue and paints it at once, without waiting for the
// desktop compositor to show the change.
extern "C" void rdx_fixture_flip(void* handle) {
    HWND window = static_cast<HWND>(handle);
    color = color == RGB(255, 0, 0) ? RGB(0, 0, 255) : RGB(255, 0, 0);
    InvalidateRect(window, nullptr, FALSE);
    UpdateWindow(window);
}

extern "C" void rdx_fixture_receipts(Receipts* output) {
    if (output) *output = receipts;
}

// One step of a moving pattern: the window changes colour and the call returns once the desktop
// compositor has shown the change, so repeated steps run at the display's refresh rate.
extern "C" void rdx_fixture_step(void* handle) {
    HWND window = static_cast<HWND>(handle);
    MSG message{};
    while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    color = color == RGB(255, 0, 0) ? RGB(0, 0, 255) : RGB(255, 0, 0);
    InvalidateRect(window, nullptr, FALSE);
    UpdateWindow(window);
    DwmFlush();
}

// The primary display's current refresh rate in hertz, 0 when Windows does not say.
extern "C" uint32_t rdx_fixture_refresh_hz() {
    HDC screen = GetDC(nullptr);
    if (!screen) return 0;
    const int hz = GetDeviceCaps(screen, VREFRESH);
    ReleaseDC(nullptr, screen);
    return hz > 1 ? static_cast<uint32_t>(hz) : 0;
}

// A software (WARP) Direct3D 11 device, which needs no display or session, for tests of the
// native drawing code. Release it with rdx_fixture_release.
extern "C" void* rdx_fixture_warp_device() {
    ComPtr<ID3D11Device> device;
    D3D_FEATURE_LEVEL level{};
    if (FAILED(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_WARP, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                 nullptr, 0, D3D11_SDK_VERSION, &device, &level, nullptr))) return nullptr;
    return device.Detach();
}

// A BGRA render-target texture of `width` x `height` holding `bgra` (tightly packed rows).
extern "C" void* rdx_fixture_texture(void* device, uint32_t width, uint32_t height, const uint8_t* bgra) {
    if (!device || !bgra) return nullptr;
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    D3D11_SUBRESOURCE_DATA data{};
    data.pSysMem = bgra;
    data.SysMemPitch = width * 4;
    ComPtr<ID3D11Texture2D> texture;
    if (FAILED(static_cast<ID3D11Device*>(device)->CreateTexture2D(&desc, &data, &texture))) return nullptr;
    return texture.Detach();
}

// Copies the texture's pixels, tightly packed, into `out` (`length` must be exactly their size).
extern "C" int rdx_fixture_read(void* texture, uint8_t* out, size_t length) {
    auto* source = static_cast<ID3D11Texture2D*>(texture);
    if (!source || !out) return 0;
    D3D11_TEXTURE2D_DESC desc{};
    source->GetDesc(&desc);
    if (length != static_cast<size_t>(desc.Width) * desc.Height * 4) return 0;
    ComPtr<ID3D11Device> device;
    source->GetDevice(&device);
    ComPtr<ID3D11DeviceContext> context;
    device->GetImmediateContext(&context);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ComPtr<ID3D11Texture2D> staging;
    if (FAILED(device->CreateTexture2D(&desc, nullptr, &staging))) return 0;
    context->CopyResource(staging.Get(), source);
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return 0;
    for (uint32_t row = 0; row < desc.Height; ++row) {
        std::memcpy(out + static_cast<size_t>(row) * desc.Width * 4,
                    static_cast<const uint8_t*>(mapped.pData) + static_cast<size_t>(row) * mapped.RowPitch,
                    static_cast<size_t>(desc.Width) * 4);
    }
    context->Unmap(staging.Get(), 0);
    return 1;
}

extern "C" void rdx_fixture_release(void* object) {
    if (object) static_cast<IUnknown*>(object)->Release();
}
