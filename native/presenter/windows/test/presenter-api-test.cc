// Test for the Windows presenter library's portable part through its C interface (rdx_presenter_windows.h), with no
// window and no endpoint: a display that records what it is asked and hands out plain textures of a device it makes,
// frames from a directory written by windows-harness/encode-frames.exe, and the five reports of the frame sink.
// Media Foundation decodes on Direct3D 11 without a desktop, so this runs in a service session too; the swap chain
// and the composition tree (window-display.cc) need a window and are covered by window-display-test.cc.
// Build and run with native/presenter/windows/test-presenter.mjs.
// Usage: presenter-api-test.exe DIR WIDTH HEIGHT
#include <windows.h>

#include <d3d11.h>
#include <dxgi1_2.h>
#include <wrl/client.h>

#include <algorithm>
#include <atomic>
#include <cmath>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <functional>
#include <iterator>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_set>
#include <utility>
#include <vector>

#include "rdx_presenter_windows.h"

using Microsoft::WRL::ComPtr;

namespace {

int failures = 0;
#define CHECK(condition)                                                                 \
  do {                                                                                   \
    if (!(condition)) {                                                                  \
      std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #condition); \
      ++failures;                                                                        \
    }                                                                                    \
  } while (0)
// A check the rest of a test depends on: it fails the test and ends it.
#define REQUIRE(condition)                                                                 \
  do {                                                                                     \
    if (!(condition)) {                                                                    \
      std::fprintf(stderr, "%s:%d: REQUIRE failed: %s\n", __FILE__, __LINE__, #condition); \
      ++failures;                                                                          \
      return;                                                                              \
    }                                                                                      \
  } while (0)

constexpr uint32_t kRecoverStreamError = 5;
uint32_t picture_width = 0, picture_height = 0;

// Everything the library's threads tell the test is recorded under one lock, and each record wakes the waiter.
std::mutex record_mutex;
std::condition_variable record_changed;

// Waits for something the library must do. A wait that runs out is a failure of the test, never a pass.
bool WaitFor(const std::function<bool()>& reached) {
  std::unique_lock<std::mutex> lock(record_mutex);
  return record_changed.wait_for(lock, std::chrono::seconds(30), reached);
}

// ---- The owner's clock: the performance counter, with every reading kept, so a stamp that is no reading of it shows ----

std::unordered_set<int64_t> readings;
int64_t OwnerClock() {
  LARGE_INTEGER now, frequency;
  QueryPerformanceCounter(&now);
  QueryPerformanceFrequency(&frequency);
  // Offset from the counter, so that a library that read the counter itself would stamp something else.
  const int64_t us = now.QuadPart / frequency.QuadPart * 1'000'000 + now.QuadPart % frequency.QuadPart * 1'000'000 / frequency.QuadPart +
                     3'600'000'000;
  std::lock_guard<std::mutex> guard(record_mutex);
  readings.insert(us);
  return us;
}
// Under record_mutex.
bool IsOwnerReading(int64_t us) { return readings.count(us) != 0; }

// ---- Frames ----

struct AccessUnit {
  std::vector<uint8_t> bytes;
  bool key = false;
};

std::vector<uint8_t> ReadAll(const std::filesystem::path& path) {
  std::ifstream file(path, std::ios::binary);
  return std::vector<uint8_t>(std::istreambuf_iterator<char>(file), {});
}

// An access unit with an IDR slice (NAL type 5 after a four-byte start code) is a key frame.
bool HasIdr(const std::vector<uint8_t>& unit) {
  for (size_t i = 0; i + 4 < unit.size(); ++i)
    if (unit[i] == 0 && unit[i + 1] == 0 && unit[i + 2] == 0 && unit[i + 3] == 1 && (unit[i + 4] & 0x1f) == 5) return true;
  return false;
}

std::vector<AccessUnit> LoadFrames(const std::filesystem::path& directory) {
  const std::vector<uint8_t> manifest_bytes = ReadAll(directory / "manifest.json");
  const std::string manifest(manifest_bytes.begin(), manifest_bytes.end());
  std::vector<AccessUnit> units;
  for (size_t at = 0; (at = manifest.find("\"file\": \"", at)) != std::string::npos;) {
    at += 9;
    AccessUnit unit;
    unit.bytes = ReadAll(directory / manifest.substr(at, manifest.find('"', at) - at));
    unit.key = HasIdr(unit.bytes);
    units.push_back(std::move(unit));
  }
  return units;
}

// ---- The display: records, and hands out a texture of its own device as the surface ----

struct Display {
  ComPtr<ID3D11Device> device;
  ComPtr<ID3D11Texture2D> surface;
  ComPtr<IDXGIAdapter1> adapter;   // the adapter devices are made on; null for the default one
  bool no_device = false;          // answers `device` with NULL
  bool another_device = false;     // the next `device` answers with a new device
  // Under record_mutex.
  int32_t fail_next_present = 0;   // a status the next `present` answers with instead of presenting
  bool hold_presented = false;     // `presented` cannot say yet
  // `back_buffer` and `present` wait while these are set; each wait is counted as it begins.
  bool hold_back_buffer = false, hold_present = false;
  int held_back_buffers = 0, held_presents = 0;
  int device_calls = 0, resizes = 0, presents = 0, presented_questions = 0, released = 0, late_calls = 0;
  uint32_t width = 0, height = 0;
  int64_t last_present_us = 0;

  void Note(int Display::* counter) {
    std::lock_guard<std::mutex> guard(record_mutex);
    if (released) ++late_calls;
    if (counter) ++(this->*counter);
    record_changed.notify_all();
  }
};

Display* OfDisplay(void* context) { return static_cast<Display*>(context); }

void* DisplayDevice(void* context) {
  Display* display = OfDisplay(context);
  display->Note(&Display::device_calls);
  if (display->no_device) return nullptr;
  if (!display->device || display->another_device) {
    display->another_device = false;
    display->surface.Reset();
    display->device.Reset();
    const D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
    if (FAILED(D3D11CreateDevice(display->adapter.Get(), display->adapter ? D3D_DRIVER_TYPE_UNKNOWN : D3D_DRIVER_TYPE_HARDWARE, nullptr,
                                 D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, levels, 2, D3D11_SDK_VERSION,
                                 &display->device, nullptr, nullptr)))
      return nullptr;
  }
  display->device->AddRef();
  return display->device.Get();
}

int32_t DisplayResize(void* context, uint32_t width, uint32_t height) {
  Display* display = OfDisplay(context);
  D3D11_TEXTURE2D_DESC desc{};
  desc.Width = width;
  desc.Height = height;
  desc.MipLevels = 1;
  desc.ArraySize = 1;
  desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
  desc.SampleDesc.Count = 1;
  desc.BindFlags = D3D11_BIND_RENDER_TARGET;
  display->surface.Reset();
  const HRESULT made = display->device->CreateTexture2D(&desc, nullptr, &display->surface);
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    display->width = width;
    display->height = height;
  }
  display->Note(&Display::resizes);
  return SUCCEEDED(made) ? RDX_PRESENTER_WINDOWS_OK : RDX_PRESENTER_WINDOWS_INTERNAL;
}

void* DisplayBackBuffer(void* context) {
  Display* display = OfDisplay(context);
  display->Note(nullptr);
  {
    std::unique_lock<std::mutex> lock(record_mutex);
    if (display->hold_back_buffer) {
      ++display->held_back_buffers;
      record_changed.notify_all();
      record_changed.wait(lock, [&] { return !display->hold_back_buffer; });
    }
  }
  if (!display->surface) return nullptr;
  display->surface->AddRef();
  return display->surface.Get();
}

int32_t DisplayPresent(void* context, uint32_t* present_id) {
  Display* display = OfDisplay(context);
  const int64_t now = OwnerClock();
  std::unique_lock<std::mutex> lock(record_mutex);
  if (display->hold_present) {
    ++display->held_presents;
    record_changed.notify_all();
    record_changed.wait(lock, [&] { return !display->hold_present; });
  }
  if (display->released) ++display->late_calls;
  if (display->fail_next_present) {
    const int32_t status = display->fail_next_present;
    display->fail_next_present = 0;
    record_changed.notify_all();
    return status;
  }
  *present_id = static_cast<uint32_t>(++display->presents);
  display->last_present_us = now;
  record_changed.notify_all();
  return RDX_PRESENTER_WINDOWS_OK;
}

// Every present reaches this display's "glass" as it is made.
int32_t DisplayPresented(void* context, uint32_t* present_id, int64_t* glass_us) {
  Display* display = OfDisplay(context);
  std::lock_guard<std::mutex> guard(record_mutex);
  if (display->released) ++display->late_calls;
  ++display->presented_questions;
  record_changed.notify_all();
  if (!display->presents || display->hold_presented) return 0;
  *present_id = static_cast<uint32_t>(display->presents);
  *glass_us = display->last_present_us;
  return 1;
}

int32_t DisplayWaitFrame(void* context, uint32_t) {
  OfDisplay(context)->Note(nullptr);
  return 1;
}

void DisplayRelease(void* context) {
  std::lock_guard<std::mutex> guard(record_mutex);
  ++OfDisplay(context)->released;
}

rdx_presenter_windows_display DisplayInterface(Display& display) {
  rdx_presenter_windows_display out{};
  out.struct_size = sizeof out;
  out.context = &display;
  out.device = &DisplayDevice;
  out.resize = &DisplayResize;
  out.back_buffer = &DisplayBackBuffer;
  out.present = &DisplayPresent;
  out.presented = &DisplayPresented;
  out.wait_frame = &DisplayWaitFrame;
  out.release = &DisplayRelease;
  return out;
}

// The surface's BGRA pixels, row after row, as the device has them once everything issued before was drawn. Empty
// when it cannot be read.
std::vector<uint8_t> SurfacePixels(Display& display) {
  if (!display.surface) return {};
  D3D11_TEXTURE2D_DESC desc{};
  display.surface->GetDesc(&desc);
  desc.BindFlags = 0;
  desc.Usage = D3D11_USAGE_STAGING;
  desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
  ComPtr<ID3D11Texture2D> staging;
  ComPtr<ID3D11DeviceContext> context;
  display.device->GetImmediateContext(&context);
  if (FAILED(display.device->CreateTexture2D(&desc, nullptr, &staging))) return {};
  context->CopyResource(staging.Get(), display.surface.Get());
  D3D11_MAPPED_SUBRESOURCE mapped{};
  if (FAILED(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return {};
  std::vector<uint8_t> pixels(size_t{desc.Width} * desc.Height * 4);
  for (UINT y = 0; y < desc.Height; ++y)
    std::memcpy(pixels.data() + size_t{y} * desc.Width * 4, static_cast<const uint8_t*>(mapped.pData) + size_t{y} * mapped.RowPitch,
                size_t{desc.Width} * 4);
  context->Unmap(staging.Get(), 0);
  return pixels;
}

// True when the surface holds something other than the zeroes it was made with.
bool SurfaceWasDrawnInto(Display& display) {
  const std::vector<uint8_t> pixels = SurfacePixels(display);
  for (size_t i = 0; i < pixels.size(); i += 4)
    if (pixels[i] || pixels[i + 1] || pixels[i + 2]) return true;
  return false;
}

// ---- The core's side of the sink: the five reports, and the shell's events ----

struct Report {
  enum Kind { kDecoded, kPresented, kDecodeFailed, kDecodeStalled, kRequestKeyframe } kind;
  int attempt;  // the attempt the test had begun when the report arrived
  uint32_t frame_id = 0;
  int64_t first_us = 0, second_us = 0;
  int32_t hidden = 0;
  uint32_t width = 0, height = 0, reason = 0;
};

struct Shell {
  // Under record_mutex.
  std::vector<Report> reports;
  int attempt = 0;
  int picture_sizes = 0, device_losses = 0;
  uint32_t width = 0, height = 0;

  void Add(Report report) {
    std::lock_guard<std::mutex> guard(record_mutex);
    report.attempt = attempt;
    reports.push_back(report);
    record_changed.notify_all();
  }
  // Under record_mutex.
  int Count(Report::Kind kind, int of_attempt, uint32_t frame_id) const {
    return static_cast<int>(std::count_if(reports.begin(), reports.end(), [&](const Report& report) {
      return report.kind == kind && report.attempt == of_attempt && report.frame_id == frame_id;
    }));
  }
  int CountKind(Report::Kind kind) const {
    return static_cast<int>(std::count_if(reports.begin(), reports.end(), [&](const Report& report) { return report.kind == kind; }));
  }
};

Shell* OfShell(void* context) { return static_cast<Shell*>(context); }

void Decoded(void* context, uint32_t frame_id, int64_t decoded_us, int32_t hidden, uint32_t width, uint32_t height) {
  OfShell(context)->Add(Report{Report::kDecoded, 0, frame_id, decoded_us, 0, hidden, width, height, 0});
}
void Presented(void* context, uint32_t frame_id, int64_t presented_us, int64_t glass_us) {
  OfShell(context)->Add(Report{Report::kPresented, 0, frame_id, presented_us, glass_us, 0, 0, 0, 0});
}
void DecodeFailed(void* context, uint32_t frame_id) { OfShell(context)->Add(Report{Report::kDecodeFailed, 0, frame_id}); }
void DecodeStalled(void* context) { OfShell(context)->Add(Report{Report::kDecodeStalled, 0}); }
void RequestKeyframe(void* context, uint32_t frame_id, uint32_t reason) {
  OfShell(context)->Add(Report{Report::kRequestKeyframe, 0, frame_id, 0, 0, 0, 0, 0, reason});
}

void PictureSize(void* context, uint32_t width, uint32_t height) {
  std::lock_guard<std::mutex> guard(record_mutex);
  Shell* shell = OfShell(context);
  ++shell->picture_sizes;
  shell->width = width;
  shell->height = height;
  record_changed.notify_all();
}
void DeviceLostEvent(void* context) {
  std::lock_guard<std::mutex> guard(record_mutex);
  ++OfShell(context)->device_losses;
  record_changed.notify_all();
}

// A presenter with its recording display and shell, attached as the core attaches a sink.
struct Fixture {
  Display display;
  Shell shell;
  rdx_presenter_windows* presenter = nullptr;
  rdx_frame_sink sink{};
  int32_t status = RDX_PRESENTER_WINDOWS_INTERNAL;

  // The display's devices are made on `adapter`, or on the default adapter when it is null.
  explicit Fixture(ComPtr<IDXGIAdapter1> adapter = nullptr) {
    display.adapter = std::move(adapter);
    const rdx_presenter_windows_display interface_ = DisplayInterface(display);
    rdx_presenter_windows_events events{};
    events.struct_size = sizeof events;
    events.context = &shell;
    events.picture_size = &PictureSize;
    events.device_lost = &DeviceLostEvent;
    status = rdx_presenter_windows_create(&interface_, &OwnerClock, &events, &presenter);
    if (status != RDX_PRESENTER_WINDOWS_OK) return;
    rdx_presenter_windows_frame_sink(presenter, &sink);
    rdx_frame_reports reports{};
    reports.struct_size = sizeof reports;
    reports.context = &shell;
    reports.decoded = &Decoded;
    reports.presented = &Presented;
    reports.decode_failed = &DecodeFailed;
    reports.decode_stalled = &DecodeStalled;
    reports.request_keyframe = &RequestKeyframe;
    sink.attached(sink.sink, &reports);
  }
  ~Fixture() { rdx_presenter_windows_destroy(presenter); }

  void Begin() {
    int attempt = 0;
    {
      std::lock_guard<std::mutex> guard(record_mutex);
      attempt = shell.attempt + 1;
    }
    // When this returns every later report is the new attempt's, so the test counts them for it from here.
    sink.attempt_began(sink.sink, static_cast<uint32_t>(attempt));
    std::lock_guard<std::mutex> guard(record_mutex);
    shell.attempt = attempt;
  }

  void Feed(uint32_t frame_id, const AccessUnit& unit, uint16_t codec = 0) {
    rdx_frame frame{};
    frame.struct_size = sizeof frame;
    frame.frame_id = frame_id;
    frame.flags = unit.key ? RDX_FRAME_KEY : 0u;
    frame.codec = codec;
    frame.data = unit.bytes.data();
    frame.length = unit.bytes.size();
    frame.recv_first_us = frame.recv_last_us = frame.complete_us = OwnerClock();
    sink.frame(sink.sink, &frame);
  }

  bool WaitDecoded(int attempt, uint32_t frame_id) {
    return WaitFor([&] { return shell.Count(Report::kDecoded, attempt, frame_id) > 0; });
  }
  bool WaitPresented(int attempt, uint32_t frame_id) {
    return WaitFor([&] { return shell.Count(Report::kPresented, attempt, frame_id) > 0; });
  }

  rdx_presenter_windows_stats Stats() {
    rdx_presenter_windows_stats stats{};
    stats.struct_size = sizeof stats;
    CHECK(rdx_presenter_windows_read_stats(presenter, &stats) == RDX_PRESENTER_WINDOWS_OK);
    return stats;
  }
};

// ---- Tests ----

void FramesAreDecodedShownAndReportedOnceOnTheOwnersClock(const std::vector<AccessUnit>& units) {
  Fixture fixture;
  CHECK(fixture.status == RDX_PRESENTER_WINDOWS_OK);
  if (!fixture.presenter) return;
  fixture.Begin();
  fixture.sink.attempt_presenting(fixture.sink.sink, 1);
  constexpr uint32_t kFrames = 10;
  for (uint32_t id = 1; id <= kFrames; ++id) {
    fixture.Feed(id, units[id - 1]);
    CHECK(fixture.WaitDecoded(1, id));
  }
  // The newest frame is always drawn; an older one may have been replaced before the surface took it.
  CHECK(fixture.WaitPresented(1, kFrames));
  // The probe: the first question puts the rectangle in force, and frames decoded from then on are answered for.
  double luma = -1;
  CHECK(fixture.sink.sample(fixture.sink.sink, kFrames, 0.25, 0.25, 0.75, 0.75, &luma) != 0);
  fixture.Feed(kFrames + 1, units[kFrames]);
  CHECK(fixture.WaitDecoded(1, kFrames + 1));
  CHECK(fixture.WaitPresented(1, kFrames + 1));
  CHECK(fixture.sink.sample(fixture.sink.sink, kFrames + 1, 0.25, 0.25, 0.75, 0.75, &luma) == 0);
  CHECK(luma >= 0 && luma <= 255);
  CHECK(fixture.sink.sample(fixture.sink.sink, kFrames + 2, 0.25, 0.25, 0.75, 0.75, &luma) != 0);
  const rdx_presenter_windows_stats stats = fixture.Stats();
  CHECK(stats.decoded == kFrames + 1);
  CHECK(stats.shown == 1);
  CHECK(stats.decode_errors == 0 && stats.key_requests == 0);
  rdx_presenter_windows_close(fixture.presenter);
  CHECK(SurfaceWasDrawnInto(fixture.display));
  std::lock_guard<std::mutex> guard(record_mutex);
  int presented_reports = 0;
  for (uint32_t id = 1; id <= kFrames + 1; ++id) {
    // Each frame is acknowledged as decoded exactly once, and as presented at most once and only after it decoded.
    CHECK(fixture.shell.Count(Report::kDecoded, 1, id) == 1);
    CHECK(fixture.shell.Count(Report::kPresented, 1, id) <= 1);
    presented_reports += fixture.shell.Count(Report::kPresented, 1, id);
  }
  CHECK(static_cast<uint64_t>(presented_reports) == stats.presented);
  bool decoded_seen[kFrames + 2] = {};
  for (const Report& report : fixture.shell.reports) {
    if (report.kind == Report::kDecoded) {
      decoded_seen[report.frame_id] = true;
      CHECK(IsOwnerReading(report.first_us));
      CHECK(report.hidden == 0);
      CHECK(report.width == picture_width && report.height == picture_height);
    } else if (report.kind == Report::kPresented) {
      CHECK(decoded_seen[report.frame_id]);
      CHECK(IsOwnerReading(report.first_us) && IsOwnerReading(report.second_us));
    }
  }
  // A clean stream fails, stalls and asks for nothing.
  CHECK(fixture.shell.CountKind(Report::kDecodeFailed) + fixture.shell.CountKind(Report::kDecodeStalled) +
        fixture.shell.CountKind(Report::kRequestKeyframe) == 0);
  CHECK(fixture.shell.picture_sizes == 1);
  CHECK(fixture.shell.width == picture_width && fixture.shell.height == picture_height);
  // The surface was made the picture's size once, before anything was shown on it.
  CHECK(fixture.display.resizes == 1);
  CHECK(fixture.display.width == picture_width && fixture.display.height == picture_height);
  CHECK(fixture.display.presents >= presented_reports);
}

void TheLastFrameStaysWhileAnAttemptEndsAndTheNextBegins(const std::vector<AccessUnit>& units) {
  Fixture fixture;
  if (!fixture.presenter) return;
  fixture.Begin();
  fixture.sink.attempt_presenting(fixture.sink.sink, 1);
  // The display does not say yet that the first present reached the screen, so the library goes on asking: each
  // question is one pass of its render thread, which is how the test knows that passes were made.
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    fixture.display.hold_presented = true;
  }
  fixture.Feed(1, units[0]);
  CHECK(WaitFor([&] { return fixture.display.presents == 1; }));
  fixture.sink.attempt_ended(fixture.sink.sink, 1, 2);
  // A frame of the ended attempt that still arrives is decoded, and not drawn, however many passes follow.
  fixture.Feed(2, units[1]);
  CHECK(fixture.WaitDecoded(1, 2));
  int questions = 0;
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    questions = fixture.display.presented_questions;
  }
  CHECK(WaitFor([&] { return fixture.display.presented_questions >= questions + 3; }));
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    CHECK(fixture.display.presents == 1);
    fixture.display.hold_presented = false;
  }
  CHECK(fixture.WaitPresented(1, 1));
  CHECK(fixture.Stats().shown == 1);
  fixture.Begin();
  CHECK(fixture.Stats().shown == 1);
  // A new attempt is a new stream: it starts over from a key frame.
  fixture.Feed(1, units[0]);
  CHECK(fixture.WaitPresented(2, 1));
  rdx_presenter_windows_close(fixture.presenter);
  std::lock_guard<std::mutex> guard(record_mutex);
  // One present more: the new attempt's first frame. The ended attempt's late frame never reached the surface.
  CHECK(fixture.display.presents == 2);
  CHECK(fixture.shell.Count(Report::kPresented, 1, 2) == 0);
}

void AfterCloseNothingIsReportedOrDrawnAndTheDisplayIsReleasedOnce(const std::vector<AccessUnit>& units) {
  Display* display = nullptr;
  int reports_at_close = 0, presents_at_close = 0, picture_sizes_at_close = 0;
  Shell* shell = nullptr;
  {
    auto fixture = std::make_unique<Fixture>();
    if (!fixture->presenter) return;
    display = &fixture->display;
    shell = &fixture->shell;
    fixture->Begin();
    fixture->Feed(1, units[0]);
    CHECK(fixture->WaitPresented(1, 1));
    rdx_presenter_windows_close(fixture->presenter);
    rdx_presenter_windows_close(fixture->presenter);
    {
      std::lock_guard<std::mutex> guard(record_mutex);
      reports_at_close = static_cast<int>(shell->reports.size());
      presents_at_close = display->presents;
      picture_sizes_at_close = shell->picture_sizes;
      CHECK(display->released == 0);
    }
    // The core may still hand over frames until the sink is detached: they are dropped.
    fixture->Feed(2, units[1]);
    fixture->Feed(3, units[2]);
    fixture->Begin();
    fixture->Feed(1, units[0]);
    rdx_presenter_windows_destroy(fixture->presenter);
    fixture->presenter = nullptr;
    std::lock_guard<std::mutex> guard(record_mutex);
    CHECK(static_cast<int>(shell->reports.size()) == reports_at_close);
    CHECK(shell->picture_sizes == picture_sizes_at_close);
    CHECK(display->presents == presents_at_close);
    CHECK(display->released == 1);
    CHECK(display->late_calls == 0);
  }
}

void ALostDeviceIsToldOnceAndAnotherDeviceTakesOver(const std::vector<AccessUnit>& units) {
  Fixture fixture;
  if (!fixture.presenter) return;
  fixture.Begin();
  fixture.Feed(1, units[0]);
  CHECK(fixture.WaitPresented(1, 1));
  // A monitor change that leaves the device in place asks the display and changes nothing.
  rdx_presenter_windows_display_changed(fixture.presenter, 0);
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    CHECK(fixture.display.device_calls == 1);
  }
  rdx_presenter_windows_display_changed(fixture.presenter, 1);
  fixture.Feed(2, units[1]);
  CHECK(fixture.WaitPresented(1, 2));
  ComPtr<ID3D11Device> first_device = fixture.display.device;
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    CHECK(fixture.display.device_calls == 2);
    CHECK(fixture.shell.CountKind(Report::kRequestKeyframe) == 0);
    fixture.display.fail_next_present = RDX_PRESENTER_WINDOWS_DEVICE_LOST;
  }
  fixture.Feed(3, units[2]);
  CHECK(WaitFor([&] { return fixture.shell.device_losses == 1 && fixture.shell.CountKind(Report::kDecodeStalled) == 1; }));
  // Frames that still arrive are told of no second time, and are not drawn on the lost device.
  int presents_lost = 0;
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    presents_lost = fixture.display.presents;
  }
  fixture.Feed(4, units[3]);
  CHECK(fixture.WaitDecoded(1, 4));
  // The shell answers the event on its window thread: the display has another device now.
  fixture.display.another_device = true;
  rdx_presenter_windows_display_changed(fixture.presenter, 1);
  CHECK(fixture.display.device.Get() != first_device.Get());
  // Nothing decoded on the old device is a reference on the new one: the next frame asks for a key frame instead.
  fixture.Feed(5, units[4]);
  CHECK(WaitFor([&] { return fixture.shell.CountKind(Report::kRequestKeyframe) == 1; }));
  fixture.Begin();
  fixture.Feed(1, units[0]);
  fixture.Feed(2, units[1]);
  CHECK(fixture.WaitDecoded(2, 2));
  CHECK(fixture.WaitPresented(2, 2));
  rdx_presenter_windows_close(fixture.presenter);
  // The new device's surface holds a picture: decoder and conversion were built anew on it.
  CHECK(SurfaceWasDrawnInto(fixture.display));
  std::lock_guard<std::mutex> guard(record_mutex);
  CHECK(fixture.display.device_calls == 3);
  CHECK(fixture.shell.device_losses == 1);
  CHECK(fixture.shell.CountKind(Report::kDecodeStalled) == 1);
  CHECK(fixture.shell.Count(Report::kDecoded, 1, 5) == 0);
  CHECK(fixture.shell.Count(Report::kPresented, 1, 4) == 0);
  CHECK(fixture.display.presents > presents_lost);
  for (const Report& report : fixture.shell.reports)
    if (report.kind == Report::kRequestKeyframe) CHECK(report.frame_id == 5 && report.reason == kRecoverStreamError);
}

void AWindowThatIsGoneIsDrawnNoMore(const std::vector<AccessUnit>& units) {
  Fixture fixture;
  if (!fixture.presenter) return;
  fixture.Begin();
  fixture.Feed(1, units[0]);
  CHECK(fixture.WaitPresented(1, 1));
  int presents_before = 0;
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    presents_before = fixture.display.presents;
  }
  rdx_presenter_windows_display_lost(fixture.presenter);
  CHECK(fixture.Stats().shown == 0);
  fixture.Feed(2, units[1]);
  fixture.Feed(3, units[2]);
  CHECK(fixture.WaitDecoded(1, 3));
  rdx_presenter_windows_close(fixture.presenter);
  std::lock_guard<std::mutex> guard(record_mutex);
  CHECK(fixture.display.presents == presents_before);
  for (const Report& report : fixture.shell.reports)
    if (report.kind == Report::kDecoded && report.frame_id >= 2) CHECK(report.hidden == 1);
}

void TheDecodeErrorFaultFailsFramesFromItsOnset(const std::vector<AccessUnit>& units) {
  Fixture fixture;
  if (!fixture.presenter) return;
  CHECK(rdx_presenter_windows_set_decode_error_fault(fixture.presenter, 0) == RDX_PRESENTER_WINDOWS_OK);
  fixture.Begin();
  // Before PRESENTING the fault is not in force.
  fixture.Feed(1, units[0]);
  CHECK(fixture.WaitDecoded(1, 1));
  CHECK(fixture.Stats().decode_fault_onset_us == 0);
  fixture.sink.attempt_presenting(fixture.sink.sink, 1);
  fixture.Feed(2, units[1]);
  CHECK(WaitFor([&] { return fixture.shell.Count(Report::kDecodeFailed, 1, 2) == 1; }));
  const rdx_presenter_windows_stats stats = fixture.Stats();
  CHECK(stats.decode_errors == 1);
  std::lock_guard<std::mutex> guard(record_mutex);
  CHECK(IsOwnerReading(stats.decode_fault_onset_us));
  CHECK(fixture.shell.Count(Report::kDecoded, 1, 2) == 0);
}

// ---- The agent's frame grab ----

// A grab on a thread of its own, as the agent's screenshot makes one.
struct GrabCall {
  std::atomic<bool> done{false};
  int32_t status = -1;
  rdx_presenter_windows_grab* grab = nullptr;
  std::thread thread;
  GrabCall(rdx_presenter_windows* presenter, uint32_t timeout_ms) {
    thread = std::thread([this, presenter, timeout_ms] {
      status = rdx_presenter_windows_grab_shown(presenter, timeout_ms, &grab);
      done = true;
    });
  }
  ~GrabCall() {
    if (thread.joinable()) thread.join();
    rdx_presenter_windows_grab_free(grab);
  }
};

// A grab on its own thread that is known to wait: a second grab is refused while it does. When the second one won the
// race and the thread's grab was refused for it, the thread's grab is made again. Null when none ever waited.
std::unique_ptr<GrabCall> WaitingGrab(rdx_presenter_windows* presenter, uint32_t timeout_ms) {
  for (int tries = 0; tries < 100; ++tries) {
    auto call = std::make_unique<GrabCall>(presenter, timeout_ms);
    while (!call->done) {
      rdx_presenter_windows_grab* second = nullptr;
      const int32_t status = rdx_presenter_windows_grab_shown(presenter, 0, &second);
      rdx_presenter_windows_grab_free(second);
      if (status == RDX_PRESENTER_WINDOWS_INVALID_STATE) return call;
    }
  }
  return nullptr;
}

// The colours encode-frames.exe paints, as it turns them into BT.709 video-range Y'CbCr, give or take what the encoder
// lost: the background (250, 250, 250) and the band (40, 90, 200).
bool IsNear(int value, int expected) { return std::abs(value - expected) <= 6; }
bool HasColour(const rdx_presenter_windows_grab& grab, uint32_t x, uint32_t y, int luma, int cb, int cr) {
  const uint8_t* chroma = grab.uv + size_t{y / 2} * grab.uv_stride + size_t{x / 2} * 2;
  return IsNear(grab.y[size_t{y} * grab.y_stride + x], luma) && IsNear(chroma[0], cb) && IsNear(chroma[1], cr);
}

void TheShownFrameIsGrabbedAsDecoded(const std::vector<AccessUnit>& units) {
  Fixture fixture;
  if (!fixture.presenter) return;
  fixture.Begin();
  // Nothing was drawn: the grab gives up.
  rdx_presenter_windows_grab* grab = nullptr;
  CHECK(rdx_presenter_windows_grab_shown(fixture.presenter, 100, &grab) == RDX_PRESENTER_WINDOWS_UNAVAILABLE && !grab);
  // A grab that waits is answered by the first frame drawn.
  std::unique_ptr<GrabCall> call = WaitingGrab(fixture.presenter, 30000);
  CHECK(call != nullptr);
  fixture.Feed(1, units[0]);
  if (call) {
    call->thread.join();
    CHECK(call->status == RDX_PRESENTER_WINDOWS_OK && call->grab && call->grab->frame_id == 1);
  }
  // The frame on the surface answers at once, as it was decoded.
  fixture.Feed(2, units[1]);
  CHECK(fixture.WaitPresented(1, 2));
  CHECK(rdx_presenter_windows_grab_shown(fixture.presenter, 30000, &grab) == RDX_PRESENTER_WINDOWS_OK && grab);
  if (grab) {
    CHECK(grab->struct_size == sizeof *grab && grab->frame_id == 2);
    CHECK(grab->width == picture_width && grab->height == picture_height);
    CHECK(grab->y && grab->uv && grab->y_stride >= picture_width && grab->uv_stride >= picture_width);
    CHECK(grab->matrix <= RDX_PRESENTER_WINDOWS_MATRIX_BT709);
    // The second frame's band covers rows 4 to 27; the bottom right corner is background.
    CHECK(HasColour(*grab, picture_width / 2, 12, 91, 181, 101));
    CHECK(HasColour(*grab, picture_width - 4, picture_height - 6, 231, 128, 128));
  }
  rdx_presenter_windows_grab_free(grab);
}

void OneGrabWaitsAtATimeAndClosingEndsIt() {
  Fixture fixture;
  if (!fixture.presenter) return;
  // Nothing is ever drawn, and the wait is long enough that only close can end it.
  std::unique_ptr<GrabCall> call = WaitingGrab(fixture.presenter, 60000);
  CHECK(call != nullptr);
  rdx_presenter_windows_close(fixture.presenter);
  if (call) {
    call->thread.join();
    CHECK(call->status == RDX_PRESENTER_WINDOWS_INVALID_STATE && call->grab == nullptr);
  }
  rdx_presenter_windows_grab* grab = nullptr;
  CHECK(rdx_presenter_windows_grab_shown(fixture.presenter, 0, &grab) == RDX_PRESENTER_WINDOWS_INVALID_STATE && !grab);
}

void ARefusedCreateReleasesTheDisplayItAccepted() {
  rdx_presenter_windows* presenter = nullptr;
  {
    Display display;
    const rdx_presenter_windows_display interface_ = DisplayInterface(display);
    CHECK(rdx_presenter_windows_create(&interface_, nullptr, nullptr, &presenter) == RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT);
    CHECK(display.released == 1 && display.device_calls == 0);
  }
  {
    // A display of another size is one whose functions cannot be trusted to be where they are looked for.
    Display display;
    rdx_presenter_windows_display interface_ = DisplayInterface(display);
    interface_.struct_size = sizeof interface_ - 1;
    CHECK(rdx_presenter_windows_create(&interface_, &OwnerClock, nullptr, &presenter) == RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT);
    CHECK(display.released == 0);
  }
  {
    Display display;
    rdx_presenter_windows_display interface_ = DisplayInterface(display);
    interface_.presented = nullptr;
    CHECK(rdx_presenter_windows_create(&interface_, &OwnerClock, nullptr, &presenter) == RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT);
    CHECK(display.released == 1);
  }
  {
    Display display;
    display.no_device = true;
    const rdx_presenter_windows_display interface_ = DisplayInterface(display);
    CHECK(rdx_presenter_windows_create(&interface_, &OwnerClock, nullptr, &presenter) == RDX_PRESENTER_WINDOWS_UNAVAILABLE);
    CHECK(display.released == 1 && display.device_calls == 1);
  }
  CHECK(presenter == nullptr);
}

// ---- Reserved codec id 4 ----

// Wire codec id 4 is reserved and unsupported: never offered in decoders and always rejected as a stream error,
// even when its bytes are an H.264 key frame.
void ReservedCodecIdFourIsNeitherOfferedNorDecoded(const std::vector<AccessUnit>& units) {
  constexpr uint32_t kReservedCodecId = 4u;
  Fixture fixture;
  REQUIRE(fixture.presenter);
  CHECK((fixture.sink.decoders & RDX_FRAME_CODEC_BIT(kReservedCodecId)) == 0);
  fixture.Begin();
  fixture.Feed(1, units[0]);
  REQUIRE(fixture.WaitDecoded(1, 1));
  fixture.Feed(2, units[0], kReservedCodecId);
  CHECK(WaitFor([&] { return fixture.shell.Count(Report::kRequestKeyframe, 1, 2) == 1; }));
  // The same bytes as H.264 decode: only the codec's id kept frame 2 out.
  fixture.Feed(3, units[0]);
  CHECK(fixture.WaitDecoded(1, 3));
  std::lock_guard<std::mutex> guard(record_mutex);
  CHECK(fixture.shell.Count(Report::kDecoded, 1, 2) == 0);
  for (const Report& report : fixture.shell.reports)
    if (report.kind == Report::kRequestKeyframe) CHECK(report.reason == kRecoverStreamError);
}

// Stream errors on frame 1 of a fresh attempt (P-frame, corrupt keyframe, empty frame, or
// unsupported codec) must still emit request_keyframe once even though AttemptBegan starts waiting for a key frame.
void FrameOneStreamErrorsRequestAKeyFrame(const std::vector<AccessUnit>& units) {
  constexpr uint16_t kReservedCodecId = 4u;
  Fixture fixture;
  REQUIRE(fixture.presenter);

  // Attempt 1: P-frame as frame 1 requests a key frame once; a second P-frame does not duplicate it; an IDR recovers.
  fixture.Begin();
  fixture.Feed(1, units[1]);
  CHECK(WaitFor([&] { return fixture.shell.Count(Report::kRequestKeyframe, 1, 1) == 1; }));
  fixture.Feed(2, units[2]);
  fixture.Feed(3, units[0]);
  CHECK(fixture.WaitDecoded(1, 3));
  {
    std::lock_guard<std::mutex> guard(record_mutex);
    CHECK(fixture.shell.Count(Report::kRequestKeyframe, 1, 2) == 0);
    CHECK(fixture.shell.Count(Report::kDecoded, 1, 1) == 0);
    CHECK(fixture.shell.Count(Report::kDecoded, 1, 2) == 0);
  }

  // Attempt 2: corrupt key frame as frame 1 requests a key frame; valid IDR recovers.
  const AccessUnit corrupt{{0, 0, 0, 1, 0x65, 0xff}, true};
  fixture.Begin();
  fixture.Feed(1, corrupt);
  CHECK(WaitFor([&] { return fixture.shell.Count(Report::kRequestKeyframe, 2, 1) == 1; }));
  fixture.Feed(2, units[0]);
  CHECK(fixture.WaitDecoded(2, 2));

  // Attempt 3: empty frame as frame 1 requests a key frame; valid IDR recovers.
  const AccessUnit empty{{}, true};
  fixture.Begin();
  fixture.Feed(1, empty);
  CHECK(WaitFor([&] { return fixture.shell.Count(Report::kRequestKeyframe, 3, 1) == 1; }));
  fixture.Feed(2, units[0]);
  CHECK(fixture.WaitDecoded(3, 2));

  // Attempt 4: unsupported codec as frame 1 requests a key frame; valid H.264 IDR recovers.
  fixture.Begin();
  fixture.Feed(1, units[0], kReservedCodecId);
  CHECK(WaitFor([&] { return fixture.shell.Count(Report::kRequestKeyframe, 4, 1) == 1; }));
  fixture.Feed(2, units[0]);
  CHECK(fixture.WaitDecoded(4, 2));

  std::lock_guard<std::mutex> guard(record_mutex);
  CHECK(fixture.shell.CountKind(Report::kRequestKeyframe) == 4);
  for (const Report& report : fixture.shell.reports)
    if (report.kind == Report::kRequestKeyframe) CHECK(report.reason == kRecoverStreamError);
}

}  // namespace

int wmain(int argc, wchar_t** argv) {
  if (argc != 4) return std::fprintf(stderr, "usage: presenter-api-test DIR WIDTH HEIGHT\n"), 2;
  picture_width = static_cast<uint32_t>(wcstoul(argv[2], nullptr, 10));
  picture_height = static_cast<uint32_t>(wcstoul(argv[3], nullptr, 10));
  const std::vector<AccessUnit> units = LoadFrames(argv[1]);
  // Every attempt of a test starts over from the first frame, which must be a key frame.
  if (units.size() < 12 || !units[0].key)
    return std::fprintf(stderr, "the frame directory is too short or does not start on a key frame\n"), 2;
  FramesAreDecodedShownAndReportedOnceOnTheOwnersClock(units);
  TheLastFrameStaysWhileAnAttemptEndsAndTheNextBegins(units);
  AfterCloseNothingIsReportedOrDrawnAndTheDisplayIsReleasedOnce(units);
  ALostDeviceIsToldOnceAndAnotherDeviceTakesOver(units);
  AWindowThatIsGoneIsDrawnNoMore(units);
  TheDecodeErrorFaultFailsFramesFromItsOnset(units);
  TheShownFrameIsGrabbedAsDecoded(units);
  OneGrabWaitsAtATimeAndClosingEndsIt();
  ARefusedCreateReleasesTheDisplayItAccepted();
  ReservedCodecIdFourIsNeitherOfferedNorDecoded(units);
  FrameOneStreamErrorsRequestAKeyFrame(units);
  if (failures) return std::fprintf(stderr, "%d presenter library checks failed\n", failures), 1;
  std::printf("presenter library (Windows, C interface): ok\n");
  return 0;
}
