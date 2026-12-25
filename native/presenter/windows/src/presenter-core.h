// The portable part of the Windows presenter (docs/direct.md §9, docs/superpowers/specs/2026-10-07-viewer-shell-design.md
// §4): ingest of frames (parsed with h264-parse.h, hevc-parse.h or av1-parse.h in the call that hands them over), Media
// Foundation decode on its own thread, and conversion and presentation through the display interface of
// rdx_presenter_windows.h from a render thread. It owns no endpoint and no window: frames arrive as rdx_frame, and it
// reports through rdx_frame_reports. The C interface (presenter-api.cc) drives it.
//
// Threads. One thread at a time hands over frames and says where an attempt stands (the "frame thread": the core's
// sink calls, or the addon's endpoint callbacks and its Offer while no receive thread runs). The owner's thread
// creates, closes and destroys. Neither ever waits for the decode or render thread except Close, which joins them
// for a bounded time. Reports are made under a mutex the frame thread holds only to begin an attempt and the owner's
// thread only to end reporting, so a report must return at once, as rdx_frame_sink.h requires.
#pragma once

#include <windows.h>

#include <cstdint>
#include <memory>
#include <optional>
#include <vector>

#include "rdx_presenter_windows.h"
#include "windows-dm-journal.h"

namespace rdx_windows {

struct ProbeRect {
  double x0 = 0, y0 = 0, x1 = 0, y1 = 0;
  bool operator==(const ProbeRect&) const = default;
};

// For an owner whose surface lies over another picture and is laid out, hidden and shown by the owner itself (the
// retired Electron addon's layer over Chromium was one). Every function runs on the render thread.
class SurfaceOwner {
 public:
  virtual ~SurfaceOwner() = default;
  // A render pass begins for `attempt`. True when the surface's geometry changed, so that the frame on it is drawn
  // again.
  virtual bool PassBegins(uint64_t attempt, int64_t now_us) = 0;
  // No frame is drawn while this is true.
  virtual bool SurfaceHidden() = 0;
  // A frame was drawn and handed to the display.
  virtual void FrameDrawn() = 0;
  // The pass ends: the owner shows or hides its surface. Returns the time at which it needs a pass on its own
  // account, kRenderWaitNever for none.
  virtual int64_t PassEnds(int64_t now_us) = 0;
  // The render thread ends. No function of the display is called afterwards, except its release.
  virtual void RenderEnds() = 0;
};

struct CoreEvents {
  void* context = nullptr;
  // A key frame of another size than the one before arrived. Frame thread.
  void (*picture_size)(void* context, uint32_t width, uint32_t height) = nullptr;
  // The device is gone; once for each device. Decode or render thread.
  void (*device_lost)(void* context) = nullptr;
};

struct CoreStats {
  bool shown = false;
  uint64_t decoded = 0, presented = 0, decode_errors = 0, key_requests = 0;
  int64_t fault_onset_us = 0;
};

// Optional extended operations provided by window-display.cc without changing the C ABI of
// rdx_presenter_windows_display. Matched by `wait_frame_marker == display.wait_frame` so only
// displays made by rdx_presenter_windows_window_display use them.
struct WindowDisplayHooks {
  int32_t (*wait_frame_marker)(void* context, uint32_t timeout_ms) = nullptr;
  // Waits until either the surface's frame-latency waitable object or `wake` is signaled, for at
  // most `timeout_ms`. Returns 1 when the surface is ready, 2 when `wake` fired, 0 on timeout, or
  // -1 when no waitable handle is available.
  int32_t (*wait_frame_or_wake)(void* context, HANDLE wake, uint32_t timeout_ms) = nullptr;
  // Refresh rate in Hz of the monitor showing the display's window, or 0 when unknown.
  uint32_t (*refresh_hz)(void* context) = nullptr;
  // Desired swap-chain backing dimensions for a picture of (picture_width, picture_height), enabling
  // sharp D3D11 EASU+RCAS upscaling when the window displays the picture at >= 1.15x scale.
  void (*target_size)(void* context, uint32_t picture_width, uint32_t picture_height,
                      uint32_t* out_width, uint32_t* out_height) = nullptr;
  // Sets the swap-chain logical-to-backing scale matrix so DirectComposition treats a sharp-upscaled
  // swap chain (surface_width x surface_height) as having logical extent (picture_width x picture_height).
  // Returns nonzero on success.
  int32_t (*set_scale_matrix)(void* context, uint32_t picture_width, uint32_t picture_height,
                              uint32_t surface_width, uint32_t surface_height) = nullptr;
};

void RegisterWindowDisplayHooks(const WindowDisplayHooks& hooks);

class PresenterCore {
 public:
  // Takes the display (and releases it when it fails), asks it for its device and starts the decode and render
  // threads. Null with `status` set (an RDX_PRESENTER_WINDOWS_* value) when it cannot.
  static std::unique_ptr<PresenterCore> Create(const rdx_presenter_windows_display& display, int64_t (*now_us)(),
                                               const CoreEvents& events, SurfaceOwner* owner, int32_t* status);
  // Closes if needed and releases the display.
  ~PresenterCore();
  PresenterCore(const PresenterCore&) = delete;
  PresenterCore& operator=(const PresenterCore&) = delete;

  // ---- Frame thread ----
  // Where reports go from the next attempt on.
  void Attached(const rdx_frame_reports& reports);
  // A new attempt: frame ids, parameter sets and the stall report start over, and reports made from here on are the
  // new attempt's. `receiving` says that its frames follow at once; an owner that begins an attempt earlier says so
  // with AttemptReceiving. Returns the attempt's number, which rises.
  uint64_t AttemptBegan(bool receiving);
  void AttemptReceiving();
  void AttemptPresenting();
  // No frame of the attempt is drawn any more; the one that shows stays.
  void AttemptEnded();
  void Frame(const rdx_frame& frame);

  // ---- Any thread ----
  uint64_t Attempt() const;
  // When this returns no report is running and none starts before the next AttemptBegan. Never from inside a report.
  void ReportsEnd();
  int64_t NowUs() const;
  // Decoded frames are reported as hidden while this is set. It does not stop drawing: a SurfaceOwner says that.
  void SetHidden(bool hidden);
  // Makes the render thread run a pass (its owner has something new for it).
  void Wake();
  void SetProbeRect(const std::optional<ProbeRect>& probe);
  // 0 and the mean luma of `rect` in the decoded frame `frame_id` of this attempt, or 1 when it cannot say.
  int32_t SampleFrame(uint32_t frame_id, const ProbeRect& rect, double* luma);
  std::optional<Sample> LatestSample();
  std::vector<JournalEntry> TakeJournal();
  CoreStats Stats() const;
  // RDX_FRAME_CODEC_BIT of each codec this presenter decodes in hardware on its device now: H.264, and HEVC, AV1 and
  // HEVC 4:4:4 each when DecodesInHardware says so (windows-dm-decoder.h). Asked again for each new device.
  uint32_t HardwareCodecs() const;
  // The frame on the surface, copied by the render thread for rdx_presenter_windows_grab_shown, whose statuses it
  // returns. Blocks for up to `timeout_ms`; never from inside a report or an event.
  int32_t GrabShown(uint32_t timeout_ms, rdx_presenter_windows_grab** out_grab);
  // False in a build without RDX_PRESENTER_DEVELOPMENT.
  bool SetDecodeErrorFault(uint32_t after_ms);

  // ---- Owner's thread ----
  // Asks the display for its device again; another device replaces everything made on the old one.
  void DisplayChanged();
  // Nothing is drawn any more.
  void DisplayLost();
  // Stops drawing, reporting and the events, and joins the threads for a bounded time. Idempotent.
  void Close();

  struct State;

 private:
  explicit PresenterCore(std::shared_ptr<State> state);
  std::shared_ptr<State> state_;
};

}  // namespace rdx_windows
