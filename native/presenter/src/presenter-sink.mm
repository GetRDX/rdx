// The presenter as a frame sink of the viewer core (include/rdx_presenter_sink.h). Plain C++ over the two C
// interfaces: nothing here is Apple's, and nothing calls the core.
//
// Threads. The core calls a sink's functions one at a time (rdx_frame_sink.h, "Threads"), so `frame`, `attached` and
// the three attempt notices never overlap. The presenter's reports come from its own threads, and only between
// rdx_presenter_attempt_begin and rdx_presenter_reports_end. `attached` runs before the first attempt begins, so the
// reports are in place before the first one is made, and the core keeps them valid until the sink is detached, which
// the shutdown order puts after rdx_presenter_close: from there on the presenter reports nothing.
#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>

#include "rdx_presenter_sink.h"

struct rdx_presenter_sink {
  rdx_presenter* presenter = nullptr;
  rdx_presenter_sink_events events{};
  // Where the presenter's reports go: the core's, copied in `attached`.
  rdx_frame_reports reports{};
  // The size the shell was last told of in this attempt, width in the high half. 0 before its first decoded frame.
  std::atomic<uint64_t> picture{0};
  // The display's refresh rate, which the presenter reports from its display's thread as soon as it is made, before
  // the core has attached: the rate is kept here and told to the core as it attaches. The lock makes the copy of
  // `reports`, the tell and the later reports one order; a core's report returns at once, so nothing waits under it.
  std::mutex refresh_mutex;
  uint32_t refresh_hz = 0;
  bool is_attached = false;
};

static_assert(uint32_t{RDX_PRESENTER_CODEC_H264} == uint32_t{RDX_FRAME_CODEC_H264} &&
                  uint32_t{RDX_PRESENTER_CODEC_HEVC} == uint32_t{RDX_FRAME_CODEC_HEVC} &&
                  uint32_t{RDX_PRESENTER_CODEC_AV1} == uint32_t{RDX_FRAME_CODEC_AV1},
              "the presenter's codec numbers are the core's");

namespace {

rdx_presenter_sink* Of(void* pointer) { return static_cast<rdx_presenter_sink*>(pointer); }

// ---- The presenter's reports, passed on to the core ----

void Decoded(void* context, uint32_t frame_id, int64_t decoded_us, int32_t hidden, uint32_t width, uint32_t height) {
  rdx_presenter_sink* sink = Of(context);
  const uint64_t size = (uint64_t{width} << 32) | height;
  if (sink->picture.exchange(size) != size && sink->events.picture_size)
    sink->events.picture_size(sink->events.context, width, height);
  if (sink->reports.decoded) sink->reports.decoded(sink->reports.context, frame_id, decoded_us, hidden, width, height);
}

void Presented(void* context, uint32_t frame_id, int64_t presented_us, int64_t glass_us) {
  const rdx_frame_reports& reports = Of(context)->reports;
  if (reports.presented) reports.presented(reports.context, frame_id, presented_us, glass_us);
}

void DecodeFailed(void* context, uint32_t frame_id) {
  const rdx_frame_reports& reports = Of(context)->reports;
  if (reports.decode_failed) reports.decode_failed(reports.context, frame_id);
}

void DecodeStalled(void* context) {
  const rdx_frame_reports& reports = Of(context)->reports;
  if (reports.decode_stalled) reports.decode_stalled(reports.context);
}

void RequestKeyframe(void* context, uint32_t frame_id, uint32_t recover_reason) {
  const rdx_frame_reports& reports = Of(context)->reports;
  if (reports.request_keyframe) reports.request_keyframe(reports.context, frame_id, recover_reason);
}

void DisplayRefreshHz(void* context, uint32_t hz) {
  rdx_presenter_sink* sink = Of(context);
  std::lock_guard<std::mutex> guard(sink->refresh_mutex);
  sink->refresh_hz = hz;
  if (sink->is_attached && sink->reports.display_refresh_hz) sink->reports.display_refresh_hz(sink->reports.context, hz);
}

// ---- The core's calls, passed on to the presenter ----

void Frame(void* pointer, const rdx_frame* frame) {
  if (!frame || frame->struct_size < sizeof(*frame)) return;
  // The two structs hold the same fields in the same order; each side keeps its own name for them.
  rdx_presenter_frame submitted{};
  submitted.struct_size = sizeof(submitted);
  submitted.frame_id = frame->frame_id;
  submitted.flags = ((frame->flags & RDX_FRAME_KEY) ? RDX_PRESENTER_FRAME_KEY : 0u) |
      ((frame->flags & RDX_FRAME_RECOVERY) ? RDX_PRESENTER_FRAME_RECOVERY : 0u);
  submitted.layout_gen = frame->layout_gen;
  submitted.codec = frame->codec;
  submitted.data = frame->data;
  submitted.length = frame->length;
  submitted.has_host_times = frame->has_host_times;
  submitted.clock_error_us = frame->clock_error_us;
  submitted.capture_us = frame->capture_us;
  submitted.encoded_us = frame->encoded_us;
  submitted.sent_first_us = frame->sent_first_us;
  submitted.sent_last_us = frame->sent_last_us;
  submitted.recv_first_us = frame->recv_first_us;
  submitted.recv_last_us = frame->recv_last_us;
  submitted.complete_us = frame->complete_us;
  rdx_presenter_frame_submit(Of(pointer)->presenter, &submitted);
}

int32_t Sample(void* pointer, uint32_t frame_id, double x0, double y0, double x1, double y1, double* luma) {
  return rdx_presenter_sample(Of(pointer)->presenter, frame_id, x0, y0, x1, y1, luma) == RDX_PRESENTER_OK ? 0 : 1;
}

// The core's numbers are the presenter's (rdx_presenter.h says so); the core's rule for one it does not know is auto,
// where the presenter API refuses it, so the unknown is mapped here before it reaches the presenter.
void SetFilter(void* pointer, uint32_t filter) {
  uint32_t known = RDX_PRESENTER_FILTER_AUTO;
  if (filter == RDX_FRAME_FILTER_BILINEAR) known = RDX_PRESENTER_FILTER_BILINEAR;
  else if (filter == RDX_FRAME_FILTER_SHARP) known = RDX_PRESENTER_FILTER_SHARP;
  rdx_presenter_set_filter(Of(pointer)->presenter, known);
}

void Attached(void* pointer, const rdx_frame_reports* reports) {
  if (!reports || reports->struct_size < sizeof(*reports)) return;
  rdx_presenter_sink* sink = Of(pointer);
  std::lock_guard<std::mutex> guard(sink->refresh_mutex);
  sink->reports = *reports;
  sink->is_attached = true;
  // The core starts from unknown at each attach.
  if (sink->refresh_hz && sink->reports.display_refresh_hz) sink->reports.display_refresh_hz(sink->reports.context, sink->refresh_hz);
}

// A report counts for the attempt last begun, so the reports of the attempt before end here, before the new one's can
// start. No frame is in Frame during the call, and this is no report: both of the presenter's rules hold. The picture's
// size is told again at the new attempt's first decode, since a shell may have shown something else between the two;
// no Decoded runs while it is reset.
void AttemptBegan(void* pointer, uint32_t) {
  rdx_presenter_sink* sink = Of(pointer);
  rdx_presenter_reports_end(sink->presenter);
  sink->picture.store(0);
  rdx_presenter_attempt_begin(sink->presenter);
}

void AttemptPresenting(void* pointer, uint32_t) { rdx_presenter_attempt_presenting(Of(pointer)->presenter); }

void AttemptEnded(void* pointer, uint32_t, uint32_t) { rdx_presenter_attempt_ended(Of(pointer)->presenter); }

}  // namespace

int32_t rdx_presenter_sink_create(const rdx_presenter_display* display, int64_t (*now_us)(void),
                                  const rdx_presenter_sink_events* events, rdx_presenter_sink** out_sink) {
  // An events struct of another size is refused before the presenter is asked, which would otherwise have taken the
  // display; rdx_presenter_create releases a display it refuses, so nothing is released here.
  const bool refused = !out_sink || (events && events->struct_size < sizeof(*events));
  auto sink = std::make_unique<rdx_presenter_sink>();
  if (events && !refused) sink->events = *events;
  rdx_presenter_callbacks callbacks{};
  callbacks.struct_size = sizeof(callbacks);
  callbacks.context = sink.get();
  // A clock the presenter refuses, when this sink refuses its own arguments: the presenter then releases the display
  // as it does for any argument it refuses, and one place keeps that rule.
  callbacks.now_us = refused ? nullptr : now_us;
  callbacks.decoded = &Decoded;
  callbacks.presented = &Presented;
  callbacks.decode_failed = &DecodeFailed;
  callbacks.decode_stalled = &DecodeStalled;
  callbacks.request_keyframe = &RequestKeyframe;
  callbacks.display_refresh_hz = &DisplayRefreshHz;
  rdx_presenter* presenter = nullptr;
  const int32_t status = rdx_presenter_create(display, &callbacks, out_sink ? &presenter : nullptr);
  if (status != RDX_PRESENTER_OK) return status;
  sink->presenter = presenter;
  *out_sink = sink.release();
  return RDX_PRESENTER_OK;
}

rdx_presenter* rdx_presenter_sink_presenter(rdx_presenter_sink* sink) { return sink ? sink->presenter : nullptr; }

void rdx_presenter_sink_frame_sink(rdx_presenter_sink* sink, rdx_frame_sink* out_frame_sink) {
  if (!sink || !out_frame_sink) return;
  *out_frame_sink = {};
  out_frame_sink->struct_size = sizeof(*out_frame_sink);
  out_frame_sink->sink = sink;
  out_frame_sink->frame = &Frame;
  out_frame_sink->sample = &Sample;
  out_frame_sink->attached = &Attached;
  out_frame_sink->attempt_began = &AttemptBegan;
  out_frame_sink->attempt_presenting = &AttemptPresenting;
  out_frame_sink->attempt_ended = &AttemptEnded;
  out_frame_sink->set_filter = &SetFilter;
  // The presenter's codec numbers are the core's.
  out_frame_sink->decoders = rdx_presenter_hardware_codecs();
}

void rdx_presenter_sink_destroy(rdx_presenter_sink* sink) {
  if (!sink) return;
  rdx_presenter_destroy(sink->presenter);
  delete sink;
}
