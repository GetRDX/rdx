/* The RDX presenter library for Apple platforms: decode video and show it on a CAMetalLayer.
 *
 * The library has two parts. The portable part (decoder, Metal shader and layout, layer
 * stack, ingest, journal and probe sample) builds for every Apple target. It reaches the
 * screen only through the display interface below, which the AppKit part supplies on macOS
 * (`rdx_presenter_appkit.h`: NSView parenting, CVDisplayLink, NSScreen) and the UIKit part
 * on iOS (`rdx_presenter_uikit.h`: UIView parenting, CADisplayLink, UIScreen).
 *
 * The library creates no Direct endpoint. It accepts frames and reports through five
 * callbacks; whoever owns the endpoint (the viewer core through `rdx_frame_sink.h`, as the
 * retired Electron addon did through `rdx_dm_viewer_*`) connects the two, and tells the presenter
 * where an attempt stands (begin, presenting, ended).
 *
 * Threads. "Main thread" below is the thread of the platform's views. Frames come from one
 * thread at a time. The library decodes, draws and reports on queues of its own. */
#ifndef RDX_PRESENTER_H_
#define RDX_PRESENTER_H_
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

#define RDX_PRESENTER_ABI_VERSION 1u

typedef struct rdx_presenter rdx_presenter;

enum {
  RDX_PRESENTER_OK = 0,
  RDX_PRESENTER_INVALID_ARGUMENT = 1,
  RDX_PRESENTER_INVALID_STATE = 2,
  RDX_PRESENTER_UNAVAILABLE = 3,   /* no Metal device, or nothing to answer with */
  RDX_PRESENTER_INTERNAL = 4,
};

enum { RDX_PRESENTER_FRAME_KEY = 1u, RDX_PRESENTER_FRAME_RECOVERY = 2u };

/* A frame's codec, by its id on the wire (docs/direct.md §3.4). Wire id 4 is reserved. A frame of
   any other codec is a stream error. */
enum {
  RDX_PRESENTER_CODEC_H264 = 1u,
  RDX_PRESENTER_CODEC_HEVC = 2u,
  RDX_PRESENTER_CODEC_AV1 = 3u,
  RDX_PRESENTER_CODEC_HEVC_444 = 5u
};

/* One access unit to decode and show: the fields of the Direct endpoint's frame
   (`rdx_dm_frame`, `rdx_frame`), in their order. `data` is valid only during the call.
   Times are microseconds on the clock of rdx_presenter_callbacks.now_us. */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_frame) */
  uint32_t frame_id;
  uint32_t flags;                  /* RDX_PRESENTER_FRAME_* */
  uint16_t layout_gen;
  uint16_t codec;                  /* RDX_PRESENTER_CODEC_*; 0 is H.264 */
  const uint8_t *data;             /* Access unit of `codec`: Annex-B; for AV1 a temporal unit of OBUs */
  size_t length;
  /* Host times; valid when has_host_times != 0. They only pass into the journal. */
  int32_t has_host_times;
  uint32_t clock_error_us;
  int64_t capture_us;
  int64_t encoded_us;
  int64_t sent_first_us;
  int64_t sent_last_us;
  int64_t recv_first_us;
  int64_t recv_last_us;
  int64_t complete_us;             /* when the access unit was complete */
} rdx_presenter_frame;

/* What the presenter reports, and the clock it stamps with.
 *
 * The five reports are made only while an attempt is open (rdx_presenter_attempt_begin to
 * rdx_presenter_reports_end), from any of the library's threads, one frame's in order. Each
 * must return at once and must not wait for the main thread: rdx_presenter_reports_end,
 * rdx_presenter_close and rdx_presenter_destroy wait there for a report that is running. */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_callbacks) */
  void *context;                   /* the first argument of each report */
  /* The owner's clock in microseconds. The library stamps what it stamps itself with
     nothing else. It takes no context and must stay callable for the life of the process:
     work already under way may read it shortly after rdx_presenter_destroy.
     On Apple platforms it must be the mach host clock (mach_absolute_time, the clock of
     CACurrentMediaTime, `rdx_dm_now_us` and `rdx_viewer_now_us`), because the display
     stamps `presented_us`, `glass_us` and each refresh on that clock. rdx_presenter_create
     refuses a clock of another kind, one more than a second away; a smaller offset it
     cannot tell from two readings, and such a clock makes the stages disagree. */
  int64_t (*now_us)(void);
  /* After each successful decode, with the picture's size in pixels. hidden != 0 when the
     layout hides the layer at that moment. */
  void (*decoded)(void *context, uint32_t frame_id, int64_t decoded_us, int32_t hidden,
      uint32_t width, uint32_t height);
  /* The frame reached the display at presented_us; glass_us is the refresh that showed it,
     0 when unknown. In the iOS simulator, whose Metal has no presented time, presented_us is
     when the GPU finished the commands that present the frame, earlier than the screen. */
  void (*presented)(void *context, uint32_t frame_id, int64_t presented_us, int64_t glass_us);
  void (*decode_failed)(void *context, uint32_t frame_id);
  /* A decode job got no completion for 500 ms; once per attempt. */
  void (*decode_stalled)(void *context);
  /* A stream error or a decode backlog: the presenter dropped what it had and needs a key
     frame. recover_reason is a RECOVER reason (4 decode backlog, 5 stream error). */
  void (*request_keyframe)(void *context, uint32_t frame_id, uint32_t recover_reason);
  /* Optional (NULL for none), and unlike the reports above not tied to an attempt: the
     display's refresh rate in Hz, rounded to the nearest whole number, from the nominal
     period of the refresh stamps (rdx_presenter_display_refresh). Called when a stamp first
     gives a rate and whenever a later one gives another, as when the window moves to another
     display; never for a stamp without a period, so 0 is never reported. It runs on the
     thread of the stamps, returns at once and must not wait for the main thread. None runs
     once rdx_presenter_close has returned. */
  void (*display_refresh_hz)(void *context, uint32_t hz);
} rdx_presenter_callbacks;

/* The display interface: what the portable part needs of a screen and of the view it draws
   into. The platform part implements it and calls the rdx_presenter_display_* functions
   below when something changes. Every function is called on the main thread, and none
   after rdx_presenter_destroy returns. */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_display) */
  void *context;
  /* attach != 0: puts `layer` (a CALayer the library keeps, holding `metal_layer`, its
     CAMetalLayer, under a mask) into the host view, sized to the view, and remembers
     `presenter` as the one to tell of refreshes and changes. attach == 0: takes it out
     again. */
  void (*attach_layer)(void *context, rdx_presenter *presenter, void *layer, void *metal_layer,
      int32_t attach);
  /* Starts or stops refresh stamps: while started, the platform part calls
     rdx_presenter_display_refresh once for each refresh of the display. */
  void (*set_refresh_stamps)(void *context, int32_t started);
  /* Nonzero when the display refreshes at a variable rate. */
  int32_t (*is_variable_refresh)(void *context);
  /* Pixels per point of the host view; 0 while it cannot say (the view is in no window). */
  double (*scale)(void *context);
  /* Optional (NULL for none). Before each layout is applied: the platform part may reorder
     its view and follow the window to another display. */
  void (*will_layout)(void *context);
  /* Optional (NULL for none). The last call the library makes: the platform part frees
     `context`. Made once: by rdx_presenter_destroy, or by rdx_presenter_create when it
     fails with a display whose struct_size it accepts. */
  void (*release)(void *context);
} rdx_presenter_display;

/* Creates a presenter that draws through `display` and reports through `callbacks`. Both
   are copied. The layer is hidden until an attempt's first drawable. Main thread: called
   from another it returns RDX_PRESENTER_INVALID_STATE and touches nothing, the display
   included. */
int32_t rdx_presenter_create(const rdx_presenter_display *display,
    const rdx_presenter_callbacks *callbacks, rdx_presenter **out_presenter);
/* Ends the presenter's work for good: hides the layer, takes it out of the host view, stops
   refresh stamps and ends reporting. Frames submitted afterwards are dropped. For an owner
   that must still join the thread its frames come from before it may destroy. Accepts NULL;
   idempotent. Main thread. */
void rdx_presenter_close(rdx_presenter *presenter);
/* Closes if needed and frees. No frame may be in rdx_presenter_frame_submit. Accepts NULL.
   Main thread. No report and no display function runs after it returns. */
void rdx_presenter_destroy(rdx_presenter *presenter);

/* The codecs this device decodes in hardware, bit (codec - 1) for each RDX_PRESENTER_CODEC_*:
   H.264 always, HEVC, AV1 (M3 / A17 Pro and later), and HEVC 4:4:4 (bit 4) each when VideoToolbox
   has a hardware decoder for it. Any thread. */
uint32_t rdx_presenter_hardware_codecs(void);

/* Attempts. An attempt is one run of a frame source; frame ids, parameter sets and the
   decode-stall report start over with each. */
/* A new attempt begins and reports are made again. The owner calls it before the new
   source can deliver: never while a frame is in rdx_presenter_frame_submit, and never from
   inside a report. The layer hides until the attempt's first drawable.
   RDX_PRESENTER_INVALID_STATE once the presenter is closed. */
int32_t rdx_presenter_attempt_begin(rdx_presenter *presenter);
/* The attempt's endpoint entered PRESENTING: the development fault's delay counts from
   here, and a later end holds the last frame. Any thread. */
void rdx_presenter_attempt_presenting(rdx_presenter *presenter);
/* The attempt failed or stopped: nothing new is drawn. After presenting, the layer holds
   its last frame until the layout hides it or one second passes. Any thread. */
void rdx_presenter_attempt_ended(rdx_presenter *presenter);
/* For an owner with no other picture underneath its layer: a frame that was drawn stays shown after its attempt
   ended and while the next begins, until that attempt's first drawable replaces it, in place of the one second
   above and of the hiding in rdx_presenter_attempt_begin. The layout, rdx_presenter_close and
   rdx_presenter_display_lost hide it as before. For good; call it before the first attempt. Any thread. */
void rdx_presenter_keep_last_frame(rdx_presenter *presenter);
/* Ends reporting until the next rdx_presenter_attempt_begin: when it returns no report is
   running and none starts. The owner calls it before it destroys what its reports reach,
   never from inside a report. */
void rdx_presenter_reports_end(rdx_presenter *presenter);

/* One frame, from any one thread at a time. Copies what it needs and returns; it takes no
   lock the main thread may hold. Frames over 8 MiB or beyond 240 a second are refused as a
   stream error. RDX_PRESENTER_INVALID_STATE before the first attempt began. */
int32_t rdx_presenter_frame_submit(rdx_presenter *presenter, const rdx_presenter_frame *frame);

/* Where the picture goes in the host view, in the view's points before `zoom` (the
   library multiplies every value by it), y down. `holes` are cut out of the layer so that
   views underneath show through. */
typedef struct {
  double x, y, width, height;
} rdx_presenter_rect;
#define RDX_PRESENTER_MAX_HOLES 32u
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_layout) */
  int32_t visible;                 /* 0 hides the layer; it keeps drawing */
  double x, y, width, height;
  double zoom;                     /* above 0 */
  const rdx_presenter_rect *holes; /* at most RDX_PRESENTER_MAX_HOLES; NULL with none */
  size_t hole_count;
} rdx_presenter_layout;
/* Main thread. Every number must be finite. A picture laid out larger than the host view (a
   shell's zoom) is clipped by the view, and drawn with no more pixels than its newest
   decoded frame has, up to a 4K frame's, nor fewer than fill the view. */
int32_t rdx_presenter_set_layout(rdx_presenter *presenter, const rdx_presenter_layout *layout);
/* The layout of a picture that fills an area of this size at the view's origin, visible,
   zoom 1, no holes. Main thread. */
int32_t rdx_presenter_set_size(rdx_presenter *presenter, double width, double height);

/* The scaling filter (docs/superpowers/specs/2026-10-07-quality-controls-design.md, "Viewer
   presentation"): `auto` is sharp when the drawable's long edge is at least 1.15 times the
   frame's, nearest at 1:1 and bilinear otherwise; `sharp` is an edge-adaptive upscale and a
   contrast-adaptive sharpen. The numbers are the frame sink's RDX_FRAME_FILTER_*. */
enum {
  RDX_PRESENTER_FILTER_AUTO = 0u,
  RDX_PRESENTER_FILTER_BILINEAR = 1u,
  RDX_PRESENTER_FILTER_SHARP = 2u
};
/* The filter to draw with from now on, from the next frame drawn; `auto` until it is called.
   RDX_PRESENTER_INVALID_ARGUMENT for a number not above. Any thread. `sharp` only enlarges: at
   1:1 a frame is copied and a downscale is bilinear, whatever the filter. */
int32_t rdx_presenter_set_filter(rdx_presenter *presenter, uint32_t filter);

/* The viewer's frame-rate cap, in frames a second; 0, the default, is none. While a stream
   is live a platform part asks a variable-refresh display for its top refresh
   (docs/native-presenter.md, "Variable refresh"); with a cap it asks for the lower of the
   two, so that a stream capped at 60 fps does not hold a 120 Hz panel at 120. Applies from
   the platform part's next ask. Any thread. */
int32_t rdx_presenter_set_frame_rate_cap(rdx_presenter *presenter, uint32_t cap_fps);

/* Power-saving refresh hint for variable-refresh (ProMotion) displays: 0, the default, asks
   for the display's top refresh (up to the cap) for lowest scanout latency on plugged-in LAN.
   Nonzero allows stepping down to a harmonic multiple of the stream's measured frame rate
   (for battery, Low Power Mode, or metered low-fps streams). Applies from the next ask.
   Any thread. */
int32_t rdx_presenter_set_power_saving(rdx_presenter *presenter, int32_t enabled);

/* Notes local remote-control input (pointer, touch, wheel, or keyboard sent to the host) so a
   display-link-paced presenter drains to latest-frame-wins for 500 ms instead of holding a
   depth-2 smoothness cushion. Accepts NULL. Any thread; lock-free. */
void rdx_presenter_note_input(rdx_presenter *presenter);

/* The latency probe's luma sample. Frames are sampled as they decode, in the rectangle in
   force then; each edge is 0..1 of the picture. */
typedef struct {
  double x0, y0, x1, y1;           /* x0 < x1, y0 < y1 */
} rdx_presenter_probe_rect;
/* Sets the rectangle, or clears it with NULL. Any thread. */
int32_t rdx_presenter_set_probe(rdx_presenter *presenter, const rdx_presenter_probe_rect *rect);
/* The mean luma (0-255, full range) of the rectangle in the decoded frame `frame_id` of
   this attempt. A rectangle other than the one in force is put in force, and frames decoded
   before that cannot be answered for. The library keeps the samples of the newest
   RDX_PRESENTER_SAMPLES decoded frames, each from before its frame's decoded report.
   RDX_PRESENTER_UNAVAILABLE when it cannot say. Any thread. */
#define RDX_PRESENTER_SAMPLES 64u
int32_t rdx_presenter_sample(rdx_presenter *presenter, uint32_t frame_id, double x0, double y0,
    double x1, double y1, double *luma);
/* The newest decoded frame: its id, when it was decoded, and its luma in the rectangle in
   force (NaN with none). RDX_PRESENTER_UNAVAILABLE before the first decoded frame.
   Any thread. */
int32_t rdx_presenter_newest_sample(rdx_presenter *presenter, uint32_t *frame_id, double *luma,
    int64_t *decoded_us);

/* The agent's frame grab (docs/superpowers/specs/2026-10-17-agent-mcp-design.md, "Headed
   mode"): one decoded picture copied to memory as the decoder gave it, NV12, with what is
   needed to read its colour. The numbers of `matrix`: */
enum {
  RDX_PRESENTER_MATRIX_BT601 = 0u,   /* also an untagged stream, and any matrix not below */
  RDX_PRESENTER_MATRIX_BT709 = 1u,
  RDX_PRESENTER_MATRIX_BT2020 = 2u,
  RDX_PRESENTER_MATRIX_SMPTE240 = 3u
};
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_grab), set by the library */
  uint32_t frame_id;               /* of this attempt */
  uint32_t width, height;          /* the picture's, in luma pixels */
  /* `height` rows of `width` luma bytes, row r at y + r * y_stride; then (height + 1) / 2
     rows of (width + 1) / 2 Cb, Cr byte pairs, row r at uv + r * uv_stride. */
  const uint8_t *y;
  const uint8_t *uv;
  uint32_t y_stride, uv_stride;
  uint32_t matrix;                 /* RDX_PRESENTER_MATRIX_* */
  int32_t full_range;              /* 0: luma 16-235 and chroma 16-240; else 0-255 */
} rdx_presenter_grab;
/* Copies the next picture decoded after the call begins, and waits up to `timeout_ms` for
   it; the host re-encodes its screen at least once a second while presenting, so a still
   screen answers too. *out_grab is the copy, which the caller frees with
   rdx_presenter_grab_free. One grab at a time: RDX_PRESENTER_INVALID_STATE while another
   call waits, and when the presenter is closed or closes during the wait.
   RDX_PRESENTER_UNAVAILABLE when no picture was decoded in time (the request is withdrawn:
   a later picture is not kept for anyone), RDX_PRESENTER_INTERNAL when the picture could
   not be read. A presenter nobody grabs from does nothing more per frame than read one flag.
   Any thread; it blocks, so never inside a report (the decode thread answers it). Not
   while rdx_presenter_destroy may run: close first, which ends a waiting call. */
int32_t rdx_presenter_grab_next(rdx_presenter *presenter, uint32_t timeout_ms,
    rdx_presenter_grab **out_grab);
/* Frees a copy rdx_presenter_grab_next made. Accepts NULL. Any thread, also after the
   presenter is destroyed. */
void rdx_presenter_grab_free(rdx_presenter_grab *grab);

/* Counts since the presenter was created, and whether the layer shows. */
typedef struct {
  uint32_t struct_size;            /* set by the caller to sizeof(rdx_presenter_stats) */
  int32_t shown;                   /* the layer shows a frame now (presenting or holding) */
  uint64_t decoded;
  uint64_t presented;
  uint64_t decode_errors;
  uint64_t key_requests;
  int64_t decode_fault_onset_us;   /* when the development fault began in this attempt; 0 before */
} rdx_presenter_stats;
/* Any thread. */
int32_t rdx_presenter_read_stats(rdx_presenter *presenter, rdx_presenter_stats *out_stats);

/* One frame's record in the presenter's journal. Unlike the rest of this header its times
   are milliseconds as doubles, NaN when unknown, on the callbacks' clock: the form the
   viewer's journal has (docs/direct.md §13.5), so no value is converted twice. */
typedef struct {
  uint32_t frame_id;
  uint32_t key;                    /* nonzero for a key frame */
  uint32_t bytes;
  uint32_t width, height;          /* of the frame, or of the last decoded one */
  uint32_t reserved;
  double capture_ms, encoded_ms, sent_first_ms, sent_last_ms;
  double recv_first_ms, recv_last_ms, complete_ms, clock_error_ms;
  double submitted_ms, decoded_ms, presented_ms, glass_ms;
  /* A rendered frame's present path: its render block started, the drawable was taken, the
     GPU finished. */
  double render_ms, drawable_ms, gpu_done_ms;
  double luma;                     /* in the probe rectangle; NaN with none */
} rdx_presenter_journal_entry;
#define RDX_PRESENTER_JOURNAL_ENTRIES 512u
/* Moves the records of frames that are settled (presented, skipped or failed), or a second
   old, into `entries`, oldest first, and sets *count. `capacity` must be at least
   RDX_PRESENTER_JOURNAL_ENTRIES, the most the journal holds. Any one thread at a time. */
int32_t rdx_presenter_journal_take(rdx_presenter *presenter, rdx_presenter_journal_entry *entries,
    size_t capacity, size_t *count);

/* Development fault `decode_error`: from `after_ms` after each attempt's PRESENTING, every
   submitted frame is reported as a decode error instead of being decoded. Main thread,
   before the first attempt. RDX_PRESENTER_UNAVAILABLE in a library built without
   RDX_PRESENTER_DEVELOPMENT, which contains none of it. */
int32_t rdx_presenter_set_decode_error_fault(rdx_presenter *presenter, uint32_t after_ms);

/* From the platform part. */
/* One refresh of the display: `refresh_us` is when the refresh this stamp prepares reaches
   the display, on the mach host clock, and `nominal_period_us` the display's nominal
   refresh period, never a rate-scaled one (0 when unknown: the stamp is ignored). May be
   called from the display link's thread, while refresh stamps are started. */
void rdx_presenter_display_refresh(rdx_presenter *presenter, int64_t refresh_us,
    double nominal_period_us);
/* The screen changed: the library reads is_variable_refresh again. `moved` != 0 when the
   view is on another display now, whose refresh grid is learned anew. Main thread. */
void rdx_presenter_display_changed(rdx_presenter *presenter, int32_t moved);
/* The host view left its window: the layer hides for good. Main thread. */
void rdx_presenter_display_lost(rdx_presenter *presenter);

#ifdef __cplusplus
}
#endif
#endif
