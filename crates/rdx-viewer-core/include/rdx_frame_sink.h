/* The frame interface between the RDX viewer core and a presenter.
 *
 * The core receives and reassembles video; a presenter decodes and shows it. Frames go from
 * the core's receive thread to the presenter through the sink below, and the presenter
 * reports back through the callbacks of rdx_frame_reports. Everything is plain C with fixed-width integers and
 * no platform type, so the same header serves a VideoToolbox presenter on Apple platforms
 * and a MediaCodec presenter reached through the Android NDK.
 *
 * Video frames cross no other boundary: they never pass through the core's facade.
 *
 * Guest sessions. A guest session's port (the facade's GuestSession.presenter_port) is a
 * handle these functions take too, in the same order. Its frames are the H.264 frames of a
 * guest link's host, Annex B with their parameter sets before every key frame, numbered as
 * the host numbers them (rising, with gaps where the host sent JPEG instead), with no host
 * times and layout_gen 0. The session chooses H.264 only while a sink is attached whose
 * `decoders` holds H.264's bit. Its calls come from the session's connection thread. Each run
 * of frames from a key frame is one attempt; attempt_presenting is never called, an attempt
 * ends when a JPEG picture follows it, when the key frame after a failure begins the next one,
 * or when the session gives up on video, and the attempt the session ends with is not ended.
 * A failure is a decode_failed or request_keyframe of a frame the sink still holds, a
 * decode_stalled while it holds one, or a sink that reports nothing for a frame for a second.
 * display_refresh_hz is taken and not used.
 *
 * Attempts. A session shows one Direct attempt at a time, and a retry or a move to another
 * address is a new attempt: frame ids, parameter sets and the decode-stall report start
 * over with each. The sink is told where an attempt stands (attempt_began,
 * attempt_presenting, attempt_ended), in order with the attempt's frames.
 *
 * Threads. The core calls the functions of a sink one at a time, never two at once: an
 * attempt's calls come from that attempt's receive thread, and the end of an attempt whose
 * thread is gone comes from the session's own thread. The receive thread is another one for
 * each attempt.
 *
 * Shutdown, for a presenter of `rdx_presenter.h`, in this order: rdx_presenter_close on the
 * main thread, so that a frame that is still on its way is dropped and no sink call waits
 * for the main thread; then rdx_viewer_session_detach_frame_sink, which returns once no sink
 * call is running; then rdx_presenter_destroy; and last
 * rdx_viewer_session_release_presenter_port releases the session's handle. */
#ifndef RDX_FRAME_SINK_H_
#define RDX_FRAME_SINK_H_
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

#define RDX_FRAME_SINK_ABI_VERSION 2u

/* A session of the viewer core, as its facade hands it out. */
typedef struct rdx_viewer_session rdx_viewer_session;

enum { RDX_FRAME_KEY = 1u, RDX_FRAME_RECOVERY = 2u };

/* The presenter's scaling filter, as set_filter is given it: `auto` is sharp when the
   drawable's long edge is at least 1.15 times the frame's, nearest at 1:1 and bilinear
   otherwise. */
enum { RDX_FRAME_FILTER_AUTO = 0u, RDX_FRAME_FILTER_BILINEAR = 1u, RDX_FRAME_FILTER_SHARP = 2u };

/* The codec of an access unit, by its id on the wire (docs/direct.md §3.4). H.264 and HEVC
   come as Annex-B access units with their parameter sets before every key frame; AV1 as one
   temporal unit of OBUs in the low-overhead format, its sequence header OBU first on every key
   frame. Codec id 4 is reserved (retired PyroWave) and rejected. */
enum {
  RDX_FRAME_CODEC_H264 = 1u,
  RDX_FRAME_CODEC_HEVC = 2u,
  RDX_FRAME_CODEC_AV1 = 3u,
  RDX_FRAME_CODEC_HEVC_444 = 5u
};
/* A codec's bit in rdx_frame_sink.decoders. */
#define RDX_FRAME_CODEC_BIT(codec) (1u << ((codec) - 1u))

/* One access unit: the fields of the Direct endpoint's frame (`DmFrame`, `rdx_dm_frame`). */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_frame) */
  uint32_t frame_id;
  uint32_t flags;                  /* RDX_FRAME_* */
  uint16_t layout_gen;
  uint16_t codec;                  /* RDX_FRAME_CODEC_*: the attempt's, the same for all its frames */
  const uint8_t *data;             /* one access unit of `codec`, valid only during the call */
  size_t length;
  /* Host times on the viewer clock; valid when has_host_times != 0. */
  int32_t has_host_times;
  uint32_t clock_error_us;
  int64_t capture_us;
  int64_t encoded_us;
  int64_t sent_first_us;
  int64_t sent_last_us;
  /* Viewer clock (rdx_viewer_now_us). */
  int64_t recv_first_us;
  int64_t recv_last_us;
  int64_t complete_us;
} rdx_frame;

/* The viewer core's clock, in microseconds. A presenter stamps every time it reports with
   this function and never with a clock of its own, so that all stages of a frame are on one
   clock. On Apple platforms it is CLOCK_UPTIME_RAW read as it is (mach absolute time, the
   clock a display stamps its refreshes on), so it agrees with the display's clock at any
   time, also after the computer slept; elsewhere it is the platform's monotonic clock. It
   takes no session and stays callable for the life of the process. */
int64_t rdx_viewer_now_us(void);

/* What a presenter reports. The core fills this in when a sink is attached and it stays
   valid until rdx_viewer_session_detach_frame_sink returns. Each function may be called
   from any thread, returns at once and never calls back into the presenter.

   A report counts for the attempt the sink was last told the beginning of, and is dropped
   while there is none. So when attempt_began returns, every later report must be of that
   attempt: the presenter ends the reports of the attempt before inside attempt_began
   (rdx_presenter_reports_end, then rdx_presenter_attempt_begin). A report that is still
   running then is waited for safely: no report waits for a sink call. */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_frame_reports) */
  void *context;                   /* passed back as the first argument of each function */
  /* After each successful decode, with the decoded picture's size in pixels. hidden != 0
     when the presenter's layer is not showing. */
  void (*decoded)(void *context, uint32_t frame_id, int64_t decoded_us, int32_t hidden,
      uint32_t width, uint32_t height);
  /* When the frame was handed to the display; glass_us is when it reached the glass, 0
     when unknown. */
  void (*presented)(void *context, uint32_t frame_id, int64_t presented_us, int64_t glass_us);
  void (*decode_failed)(void *context, uint32_t frame_id);
  /* A decode job got no completion in time. */
  void (*decode_stalled)(void *context);
  /* The presenter found a stream error and needs a key frame; recover_reason is a RECOVER
     reason 2-5. */
  void (*request_keyframe)(void *context, uint32_t frame_id, uint32_t recover_reason);
  /* The refresh rate of the display the presenter shows on, in Hz rounded to the nearest
     whole number, 0 when it cannot say. Unlike the five above it belongs to no attempt: it
     holds across attempts until it is reported again, and the presenter reports it when it
     first learns it and whenever it changes, as when its window moves to another display. It
     is what the viewer tells the host in each quality report, so the host does not send
     more frames than the display shows. The core keeps it as a byte: a rate above 255 is
     read as 255. It is unknown (0) from the attach of a sink until reported, and again once
     the sink is detached. */
  void (*display_refresh_hz)(void *context, uint32_t hz);
} rdx_frame_reports;

/* What a presenter offers. The presenter owns `sink`; the core only passes it back. Every
   function is called with `sink` as its first argument, by the rule under "Threads" above,
   and must return without waiting for the main thread or for a call into the core other
   than a report. */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_frame_sink) */
  void *sink;
  /* One frame, on the receive thread of the attempt it belongs to. Copy what is needed and
     return: `frame` and its data are valid only during the call. Never NULL. A presenter
     that holds this call for 3 s while its attempt presents has that attempt ended as
     no_video. */
  void (*frame)(void *sink, const rdx_frame *frame);
  /* Optional, NULL when the presenter has none: the mean luma (0-255, full range) of the
     rectangle x0..x1, y0..y1, each 0..1 of the picture, in the frame `frame_id` once it is
     decoded. Returns 0 and sets *luma, or nonzero when it cannot say. Only development
     builds of the core call it, for the latency probe. */
  int32_t (*sample)(void *sink, uint32_t frame_id, double x0, double y0, double x1, double y1,
      double *luma);
  /* Called once, from inside rdx_viewer_session_attach_frame_sink, before the first frame:
     where the presenter reports. */
  void (*attached)(void *sink, const rdx_frame_reports *reports);
  /* The three below are optional, NULL for a presenter that keeps no attempts. `attempt_id`
     names an attempt within its session; ids rise and none is used twice. */
  /* A new attempt begins: called before the first frame the sink is given of it, so an
     attempt that never delivers a frame is never begun, and the picture of the attempt
     before stays as long as the presenter holds it. No frame is in `frame` during the
     call. */
  void (*attempt_began)(void *sink, uint32_t attempt_id);
  /* The attempt's endpoint entered PRESENTING: after the frames that brought it there and
     before the next. A sink attached to an attempt that presents already is told right
     after attempt_began. */
  void (*attempt_presenting)(void *sink, uint32_t attempt_id);
  /* The attempt failed or stopped, and no frame of it follows. `reason` is the reason code
     of docs/direct.md §3.7, 0 when the end was noticed only as the next attempt began. Not
     called for an attempt that was not begun, nor once the sink was detached. */
  void (*attempt_ended)(void *sink, uint32_t attempt_id, uint32_t reason);
  /* Optional, NULL when the presenter has one filter only: the scaling filter to draw with
     from now on, an RDX_FRAME_FILTER_*. A presenter keeps `auto` until it is called and
     treats a value it does not know as `auto`. */
  void (*set_filter)(void *sink, uint32_t filter);
  /* RDX_FRAME_CODEC_BIT of each codec the presenter can decode. An attempt offers
     the codecs of the sink attached when it offers, and H.264 whatever this says; bits that
     name no codec are ignored. An attempt offered while no sink is attached offers H.264
     alone. The host chooses one of them, and every frame of the attempt carries it. */
  uint32_t decoders;
} rdx_frame_sink;

/* Attaches a presenter to a session; frames of the session's attempts then go to it. One
   sink per session. `sink` is copied. Returns 0, or nonzero when the session has one
   already, the handle is invalid or released, or `sink` is malformed (NULL, a struct_size
   below sizeof(rdx_frame_sink), or no `frame`). */
int32_t rdx_viewer_session_attach_frame_sink(rdx_viewer_session *session, const rdx_frame_sink *sink);
/* Detaches the sink that was attached through this handle. When it returns no function of
   the sink is running and none is called again, and the presenter must report nothing more.
   It waits for a sink call that is running, so it must not be called from inside one, and
   for an attach through the same handle that is under way. Idempotent. A handle through
   which no sink was attached detaches nothing: a session has one sink for all its handles,
   and the one another handle attached stays. Such a handle may be released afterwards. An
   invalid or released handle does nothing. */
void rdx_viewer_session_detach_frame_sink(rdx_viewer_session *session);
/* Gives back the retained handle from the facade's presenter_port after detach returns.
   Returns 0 exactly once. Nonzero refuses a handle not detached, invalid, NULL or already
   released; no reference is released then. Handles are never reused. */
int32_t rdx_viewer_session_release_presenter_port(rdx_viewer_session *session);

#ifdef __cplusplus
}
#endif
#endif
