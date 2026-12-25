// Hardware check of the Windows presenter's display part (window-display.cc) on a real window: a small top-level
// window with a composition tree as a shell has one, the library's window display on a visual of it, and frames from
// a directory written by windows-harness/encode-frames.exe. It needs a desktop, so it runs in the signed-in session
// and never in a service session (DirectComposition refuses there). It reads the screen at the window's centre to see
// what shows: the window's own colour before the first frame, a picture afterwards and while an attempt has ended.
// It opens one window, closes it itself and writes one JSON object to RESULT: in a few seconds on a desktop that is
// shown, and in under a minute on one that is locked or asleep, where each wait for the compositor is slow, the
// screen cannot be read (the colours are null) and no present is confirmed.
// Built by native/presenter/windows/test-presenter.mjs window-test.
// Usage: window-display-test.exe DIR RESULT
#include <windows.h>

#include <dcomp.h>
#include <dwmapi.h>
#include <wrl/client.h>

#include <atomic>
#include <cstdio>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <string>
#include <thread>
#include <vector>

#include "rdx_presenter_windows.h"

using Microsoft::WRL::ComPtr;

namespace {

constexpr COLORREF kWindowColour = RGB(255, 0, 255);
constexpr int kClientWidth = 480, kClientHeight = 300;

int64_t Clock() {
  LARGE_INTEGER now, frequency;
  QueryPerformanceCounter(&now);
  QueryPerformanceFrequency(&frequency);
  return now.QuadPart / frequency.QuadPart * 1'000'000 + now.QuadPart % frequency.QuadPart * 1'000'000 / frequency.QuadPart;
}

std::vector<uint8_t> ReadAll(const std::filesystem::path& path) {
  std::ifstream file(path, std::ios::binary);
  return std::vector<uint8_t>(std::istreambuf_iterator<char>(file), {});
}

std::vector<std::vector<uint8_t>> LoadFrames(const std::filesystem::path& directory) {
  const std::vector<uint8_t> manifest_bytes = ReadAll(directory / "manifest.json");
  const std::string manifest(manifest_bytes.begin(), manifest_bytes.end());
  std::vector<std::vector<uint8_t>> units;
  for (size_t at = 0; (at = manifest.find("\"file\": \"", at)) != std::string::npos;) {
    at += 9;
    units.push_back(ReadAll(directory / manifest.substr(at, manifest.find('"', at) - at)));
  }
  return units;
}

// What the library tells: counted, and read by the window thread.
struct Told {
  std::atomic<int> decoded{0}, presented{0}, failed{0}, stalled{0}, key_requests{0}, device_losses{0};
  std::atomic<uint32_t> width{0}, height{0};
  std::atomic<int64_t> last_glass_us{0};
};
Told* Of(void* context) { return static_cast<Told*>(context); }

void Decoded(void* context, uint32_t, int64_t, int32_t, uint32_t, uint32_t) { ++Of(context)->decoded; }
void Presented(void* context, uint32_t, int64_t, int64_t glass_us) {
  Of(context)->last_glass_us = glass_us;
  ++Of(context)->presented;
}
void DecodeFailed(void* context, uint32_t) { ++Of(context)->failed; }
void DecodeStalled(void* context) { ++Of(context)->stalled; }
void RequestKeyframe(void* context, uint32_t, uint32_t) { ++Of(context)->key_requests; }
void PictureSize(void* context, uint32_t width, uint32_t height) {
  Of(context)->width = width;
  Of(context)->height = height;
}
void DeviceLost(void* context) { ++Of(context)->device_losses; }

LRESULT CALLBACK WindowProc(HWND window, UINT message, WPARAM wparam, LPARAM lparam) {
  return DefWindowProcW(window, message, wparam, lparam);
}

// Lets the window live for `ms`, then for one composition of the desktop more, so that what was committed shows.
void Pump(DWORD ms) {
  const ULONGLONG until = GetTickCount64() + ms;
  do {
    MSG message;
    while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) DispatchMessageW(&message);
    Sleep(5);
  } while (GetTickCount64() < until);
  DwmFlush();
  DwmFlush();
}

// The colour the screen shows at the centre of the window's client area.
COLORREF CentreOnScreen(HWND window) {
  POINT centre{kClientWidth / 2, kClientHeight / 2};
  ClientToScreen(window, &centre);
  const HDC screen = GetDC(nullptr);
  const COLORREF colour = GetPixel(screen, centre.x, centre.y);
  ReleaseDC(nullptr, screen);
  return colour;
}

std::string Colour(COLORREF colour) {
  char text[32];
  snprintf(text, sizeof text, "\"%02x%02x%02x\"", GetRValue(colour), GetGValue(colour), GetBValue(colour));
  return colour == CLR_INVALID ? "null" : text;
}

int Run(const std::filesystem::path& frames, const std::filesystem::path& result_path) {
  std::string result = "{";
  const auto finish = [&](const std::string& last, int code) {
    result += last + "}\n";
    std::ofstream(result_path, std::ios::binary) << result;
    return code;
  };
  const std::vector<std::vector<uint8_t>> units = LoadFrames(frames);
  if (units.size() < 20) return finish("\"error\": \"no frames\"", 2);
  SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
  WNDCLASSEXW window_class{sizeof window_class};
  window_class.lpfnWndProc = WindowProc;
  window_class.hInstance = GetModuleHandleW(nullptr);
  window_class.hbrBackground = CreateSolidBrush(kWindowColour);
  window_class.lpszClassName = L"RdxPresenterWindowDisplayTest";
  RegisterClassExW(&window_class);
  HWND window = CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE, window_class.lpszClassName,
                                L"RDX presenter window display test", WS_POPUP, 80, 80, kClientWidth, kClientHeight, nullptr,
                                nullptr, window_class.hInstance, nullptr);
  if (!window) return finish("\"error\": \"no window\"", 2);
  ShowWindow(window, SW_SHOWNOACTIVATE);
  UpdateWindow(window);

  // A shell's tree: a root visual on the window, and under it the visual the picture goes on.
  ComPtr<IDCompositionDevice> composition;
  ComPtr<IDCompositionTarget> target;
  ComPtr<IDCompositionVisual> root, picture;
  HRESULT hr = DCompositionCreateDevice(nullptr, IID_PPV_ARGS(&composition));
  if (SUCCEEDED(hr)) hr = composition->CreateTargetForHwnd(window, TRUE, &target);
  if (SUCCEEDED(hr)) hr = composition->CreateVisual(&root);
  if (SUCCEEDED(hr)) hr = composition->CreateVisual(&picture);
  if (SUCCEEDED(hr)) hr = root->AddVisual(picture.Get(), FALSE, nullptr);
  if (SUCCEEDED(hr)) hr = target->SetRoot(root.Get());
  if (SUCCEEDED(hr)) hr = composition->Commit();
  if (FAILED(hr)) {
    char text[64];
    snprintf(text, sizeof text, "\"error\": \"composition 0x%08lx\"", static_cast<unsigned long>(hr));
    DestroyWindow(window);
    return finish(text, 2);
  }

  // From another thread than the window's the display refuses.
  int32_t off_thread = -1;
  std::thread([&] {
    rdx_presenter_windows_display refused{};
    off_thread = rdx_presenter_windows_window_display(window, composition.Get(), picture.Get(), &Clock, &refused);
  }).join();
  result += "\"off_thread_status\": " + std::to_string(off_thread) + ", ";

  rdx_presenter_windows_display display{};
  const int32_t made = rdx_presenter_windows_window_display(window, composition.Get(), picture.Get(), &Clock, &display);
  Told told;
  rdx_presenter_windows_events events{};
  events.struct_size = sizeof events;
  events.context = &told;
  events.picture_size = &PictureSize;
  events.device_lost = &DeviceLost;
  rdx_presenter_windows* presenter = nullptr;
  const int32_t created = made == RDX_PRESENTER_WINDOWS_OK ? rdx_presenter_windows_create(&display, &Clock, &events, &presenter) : -1;
  result += "\"display_status\": " + std::to_string(made) + ", \"create_status\": " + std::to_string(created) + ", ";
  if (!presenter) {
    DestroyWindow(window);
    return finish("\"error\": \"no presenter\"", 1);
  }
  rdx_frame_sink sink{};
  rdx_presenter_windows_frame_sink(presenter, &sink);
  rdx_frame_reports reports{};
  reports.struct_size = sizeof reports;
  reports.context = &told;
  reports.decoded = &Decoded;
  reports.presented = &Presented;
  reports.decode_failed = &DecodeFailed;
  reports.decode_stalled = &DecodeStalled;
  reports.request_keyframe = &RequestKeyframe;
  sink.attached(sink.sink, &reports);

  // Before the first frame the visual holds a swap chain that was never presented: the window's own colour shows.
  Pump(300);
  const COLORREF before = CentreOnScreen(window);

  const int64_t began_us = Clock();
  sink.attempt_began(sink.sink, 1);
  sink.attempt_presenting(sink.sink, 1);
  bool scaled = false;
  for (uint32_t id = 1; id <= 20; ++id) {
    rdx_frame frame{};
    frame.struct_size = sizeof frame;
    frame.frame_id = id;
    frame.flags = id == 1 ? RDX_FRAME_KEY : 0u;
    frame.data = units[id - 1].data();
    frame.length = units[id - 1].size();
    frame.recv_first_us = frame.recv_last_us = frame.complete_us = Clock();
    sink.frame(sink.sink, &frame);
    Pump(16);
    // The shell's part: the swap chain has the picture's size, and the shell scales its visual to the window.
    if (!scaled && told.width && told.height) {
      const D2D_MATRIX_3X2_F scale{static_cast<float>(kClientWidth) / static_cast<float>(told.width.load()), 0, 0,
                                   static_cast<float>(kClientHeight) / static_cast<float>(told.height.load()), 0, 0};
      picture->SetTransform(scale);
      composition->Commit();
      scaled = true;
    }
  }
  Pump(500);
  const COLORREF during = CentreOnScreen(window);
  const int64_t shown_us = Clock();
  const int64_t glass_us = told.last_glass_us.load();
  rdx_presenter_windows_stats stats{};
  stats.struct_size = sizeof stats;
  rdx_presenter_windows_read_stats(presenter, &stats);

  // The attempt ends: the last frame stays, also past the second the Electron addon's layer held it for.
  sink.attempt_ended(sink.sink, 1, 2);
  Pump(1500);
  const COLORREF after_end = CentreOnScreen(window);

  // The monitor did not change: asking again leaves the device, and the picture, in place.
  rdx_presenter_windows_display_changed(presenter, 1);
  Pump(200);
  const COLORREF after_change = CentreOnScreen(window);

  rdx_presenter_windows_close(presenter);
  Pump(200);
  const COLORREF after_close = CentreOnScreen(window);
  rdx_presenter_windows_destroy(presenter);
  composition->Commit();
  Pump(300);
  const COLORREF after_destroy = CentreOnScreen(window);
  DestroyWindow(window);

  result += "\"window_colour\": " + Colour(kWindowColour) + ", \"before_first_frame\": " + Colour(before) + ", \"while_presenting\": " +
            Colour(during) + ", \"after_attempt_ended\": " + Colour(after_end) + ", \"after_display_changed\": " + Colour(after_change) +
            ", \"after_close\": " + Colour(after_close) + ", \"after_destroy\": " + Colour(after_destroy) + ", ";
  result += "\"picture\": [" + std::to_string(told.width.load()) + ", " + std::to_string(told.height.load()) + "], \"decoded\": " +
            std::to_string(told.decoded.load()) + ", \"presented\": " + std::to_string(told.presented.load()) +
            ", \"decode_failed\": " + std::to_string(told.failed.load()) + ", \"stalled\": " + std::to_string(told.stalled.load()) +
            ", \"key_requests\": " + std::to_string(told.key_requests.load()) + ", \"device_losses\": " +
            std::to_string(told.device_losses.load()) + ", \"stats_shown\": " + std::to_string(stats.shown) +
            ", \"glass_within_run\": " + (glass_us >= began_us && glass_us <= shown_us ? "true" : "false") + ", ";
  const bool picture_shows = during != kWindowColour && during != CLR_INVALID;
  const bool ok = off_thread == RDX_PRESENTER_WINDOWS_INVALID_STATE && before == kWindowColour && picture_shows &&
                  after_end == during && after_change == during && after_close == during && told.presented > 0 &&
                  told.decoded == 20 && !told.failed && !told.stalled && !told.device_losses && glass_us >= began_us &&
                  glass_us <= shown_us;
  return finish(std::string("\"ok\": ") + (ok ? "true" : "false"), ok ? 0 : 1);
}

}  // namespace

int wmain(int argc, wchar_t** argv) {
  if (argc != 3) return fprintf(stderr, "usage: window-display-test DIR RESULT\n"), 2;
  return Run(argv[1], argv[2]);
}
