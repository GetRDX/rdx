/* A presenter of `rdx_presenter.h` as a frame sink of the viewer core (`rdx_frame_sink.h`).
 *
 * The core owns the Direct endpoint and hands frames to a sink; the presenter decodes and
 * shows them. This is the piece between the two: it feeds the presenter the sink's frames,
 * tells it where an attempt stands, and passes its reports back to the core (the display's refresh rate
 * included).
 *
 * It lives in the library's portable part, so a shell for any Apple target uses it as it
 * is, and it calls nothing of the core: the shell passes the core's clock in and attaches
 * the sink itself. A program that links no viewer core (the retired Electron addon was one)
 * links none of it.
 *
 * Order, for a shell:
 *   rdx_presenter_sink_create                         main thread
 *   rdx_presenter_sink_frame_sink, then rdx_viewer_session_attach_frame_sink
 *   ...
 *   rdx_presenter_close(rdx_presenter_sink_presenter(sink))   main thread
 *   rdx_viewer_session_detach_frame_sink
 *   rdx_presenter_sink_destroy                        main thread
 *   and last the session's handle is released. */
#ifndef RDX_PRESENTER_SINK_H_
#define RDX_PRESENTER_SINK_H_
#include "rdx_frame_sink.h"
#include "rdx_presenter.h"
#ifdef __cplusplus
extern "C" {
#endif

typedef struct rdx_presenter_sink rdx_presenter_sink;

/* What the sink tells its shell. Optional as a whole (NULL for none). */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_sink_events) */
  void *context;
  /* Optional (NULL for none). The decoded picture has another size than the one before,
     in pixels; the first decoded frame of each attempt counts, also at the size before. Called from one of the
     library's threads: hand off and return, and never call into the sink or the presenter
     from inside it. Not called once rdx_presenter_close returned. */
  void (*picture_size)(void *context, uint32_t width, uint32_t height);
} rdx_presenter_sink_events;

/* Creates a presenter that draws through `display` and stamps with `now_us`, which is the
   core's clock (rdx_viewer_now_us), and the sink in front of it. `display` and `events`
   are copied. As rdx_presenter_create: main thread, the same statuses, and a display it
   accepts is released by it when it fails. */
int32_t rdx_presenter_sink_create(const rdx_presenter_display *display, int64_t (*now_us)(void),
    const rdx_presenter_sink_events *events, rdx_presenter_sink **out_sink);
/* The presenter, for its layout, its statistics and its settings. The sink owns it: never
   destroy it, and never begin or end an attempt or submit a frame on it. */
rdx_presenter *rdx_presenter_sink_presenter(rdx_presenter_sink *sink);
/* Fills `out_frame_sink` with what rdx_viewer_session_attach_frame_sink takes. The sink
   stands for one session at a time. */
void rdx_presenter_sink_frame_sink(rdx_presenter_sink *sink, rdx_frame_sink *out_frame_sink);
/* Destroys the presenter and frees the sink. The sink must be detached from its session
   (or never have been attached). Accepts NULL. Main thread. */
void rdx_presenter_sink_destroy(rdx_presenter_sink *sink);

#ifdef __cplusplus
}
#endif
#endif
