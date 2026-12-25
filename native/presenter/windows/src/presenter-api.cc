// The C interface of the Windows presenter (rdx_presenter_windows.h) over its portable part (presenter-core.h): the
// presenter as a frame sink of the viewer core. Nothing here calls the core; the shell attaches the sink itself.
#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <memory>

#include "presenter-core.h"
#include "rdx_presenter_windows.h"

struct rdx_presenter_windows {
  std::unique_ptr<rdx_windows::PresenterCore> core;
  rdx_presenter_windows_events events{};
  // The size the shell was last told of, width in the high half. 0 before the first key frame.
  std::atomic<uint64_t> picture{0};
};

namespace {

rdx_presenter_windows* Of(void* pointer) { return static_cast<rdx_presenter_windows*>(pointer); }

// ---- The portable part's events, passed on to the shell ----

void PictureSize(void* context, uint32_t width, uint32_t height) {
  rdx_presenter_windows* presenter = Of(context);
  const uint64_t size = (uint64_t{width} << 32) | height;
  // Each attempt's first key frame tells its size; the shell hears only of a size that differs.
  if (presenter->picture.exchange(size) != size && presenter->events.picture_size)
    presenter->events.picture_size(presenter->events.context, width, height);
}

void DeviceLost(void* context) {
  rdx_presenter_windows* presenter = Of(context);
  if (presenter->events.device_lost) presenter->events.device_lost(presenter->events.context);
}

// ---- The core's sink calls, passed on to the portable part ----

void Frame(void* pointer, const rdx_frame* frame) {
  if (frame && frame->struct_size >= sizeof(*frame)) Of(pointer)->core->Frame(*frame);
}

int32_t Sample(void* pointer, uint32_t frame_id, double x0, double y0, double x1, double y1, double* luma) {
  return Of(pointer)->core->SampleFrame(frame_id, rdx_windows::ProbeRect{x0, y0, x1, y1}, luma);
}

void Attached(void* pointer, const rdx_frame_reports* reports) {
  if (reports && reports->struct_size >= sizeof(*reports)) Of(pointer)->core->Attached(*reports);
}

// A report counts for the attempt last begun: the portable part ends the reports of the attempt before as it begins
// this one. The attempt's frames follow at once (rdx_frame_sink.h), so its stall clock starts here.
void AttemptBegan(void* pointer, uint32_t) { Of(pointer)->core->AttemptBegan(true); }

void AttemptPresenting(void* pointer, uint32_t) { Of(pointer)->core->AttemptPresenting(); }

void AttemptEnded(void* pointer, uint32_t, uint32_t) { Of(pointer)->core->AttemptEnded(); }

}  // namespace

int32_t rdx_presenter_windows_create(const rdx_presenter_windows_display* display, int64_t (*now_us)(void),
                                     const rdx_presenter_windows_events* events, rdx_presenter_windows** out_presenter) {
  // A display of another size is one whose `release` cannot be found: nothing of it is touched.
  if (!display || display->struct_size < sizeof(*display)) return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  if (!out_presenter || !now_us || (events && events->struct_size < sizeof(*events))) {
    if (display->release) display->release(display->context);
    return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  }
  auto presenter = std::make_unique<rdx_presenter_windows>();
  if (events) presenter->events = *events;
  rdx_windows::CoreEvents core_events;
  core_events.context = presenter.get();
  core_events.picture_size = &PictureSize;
  core_events.device_lost = &DeviceLost;
  int32_t status = RDX_PRESENTER_WINDOWS_INTERNAL;
  presenter->core = rdx_windows::PresenterCore::Create(*display, now_us, core_events, nullptr, &status);
  if (!presenter->core) return status;
  *out_presenter = presenter.release();
  return RDX_PRESENTER_WINDOWS_OK;
}

void rdx_presenter_windows_frame_sink(rdx_presenter_windows* presenter, rdx_frame_sink* out_frame_sink) {
  if (!presenter || !out_frame_sink) return;
  *out_frame_sink = {};
  out_frame_sink->struct_size = sizeof(*out_frame_sink);
  out_frame_sink->sink = presenter;
  out_frame_sink->frame = &Frame;
  out_frame_sink->sample = &Sample;
  out_frame_sink->attached = &Attached;
  out_frame_sink->attempt_began = &AttemptBegan;
  out_frame_sink->attempt_presenting = &AttemptPresenting;
  out_frame_sink->attempt_ended = &AttemptEnded;
  out_frame_sink->decoders = presenter->core->HardwareCodecs();
}

void rdx_presenter_windows_close(rdx_presenter_windows* presenter) {
  if (presenter) presenter->core->Close();
}

void rdx_presenter_windows_destroy(rdx_presenter_windows* presenter) {
  if (!presenter) return;
  presenter->core.reset();  // closes, and releases the display
  delete presenter;
}

int32_t rdx_presenter_windows_read_stats(rdx_presenter_windows* presenter, rdx_presenter_windows_stats* out_stats) {
  if (!presenter || !out_stats || out_stats->struct_size < sizeof(*out_stats)) return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  const rdx_windows::CoreStats stats = presenter->core->Stats();
  out_stats->shown = stats.shown ? 1 : 0;
  out_stats->decoded = stats.decoded;
  out_stats->presented = stats.presented;
  out_stats->decode_errors = stats.decode_errors;
  out_stats->key_requests = stats.key_requests;
  out_stats->decode_fault_onset_us = stats.fault_onset_us;
  return RDX_PRESENTER_WINDOWS_OK;
}

int32_t rdx_presenter_windows_set_decode_error_fault(rdx_presenter_windows* presenter, uint32_t after_ms) {
  if (!presenter) return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  return presenter->core->SetDecodeErrorFault(after_ms) ? RDX_PRESENTER_WINDOWS_OK : RDX_PRESENTER_WINDOWS_UNAVAILABLE;
}

void rdx_presenter_windows_display_changed(rdx_presenter_windows* presenter, int32_t moved) {
  if (presenter && moved) presenter->core->DisplayChanged();
}

void rdx_presenter_windows_display_lost(rdx_presenter_windows* presenter) {
  if (presenter) presenter->core->DisplayLost();
}

int32_t rdx_presenter_windows_grab_shown(rdx_presenter_windows* presenter, uint32_t timeout_ms,
                                         rdx_presenter_windows_grab** out_grab) {
  if (!presenter || !out_grab) return RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT;
  *out_grab = nullptr;
  return presenter->core->GrabShown(timeout_ms, out_grab);
}

void rdx_presenter_windows_grab_free(rdx_presenter_windows_grab* grab) { std::free(grab); }
