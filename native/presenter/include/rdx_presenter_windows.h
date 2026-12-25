/* The RDX presenter library for Windows: decode H.264, and HEVC and AV1 where the device decodes
 * each in hardware, with Media Foundation on Direct3D 11,
 * convert with the video processor and show on a flip-model composition swap chain.
 *
 * The library is `native/presenter/windows/`; `build.mjs` there lists its sources.
 *
 * The library has two parts, as the Apple one has (`rdx_presenter.h`). The portable part
 * (decoder, video processor, parameter-set parsing, journal, render wait and the list of
 * frames not yet acknowledged) reaches the screen only through the display interface below.
 * The display part supplies it for a window: the device on the adapter that drives the
 * window's monitor, the swap chain and its place in the shell's composition tree, the
 * frame-latency wait, and monitor and DPI changes.
 *
 * The library creates no Direct endpoint. It is a frame sink of the viewer core
 * (`rdx_frame_sink.h`): the core owns the endpoint and hands it frames, and it reports
 * through the five callbacks the core gives it when the sink is attached. It stamps every
 * time with the core's clock (`rdx_viewer_now_us`), which the shell passes in.
 *
 * The swap chain is opaque and fills one rectangle of pixels on a visual the shell provides.
 * The shell's own visuals (pill, statistics, state card) are siblings above it, so nothing
 * is ever drawn into the video. A frame that was shown stays shown while an attempt ended
 * and the next begins.
 *
 * COM objects cross as `void *`, so that the header reads without `windows.h`; each comment
 * names the interface. A pointer the library is handed is one it takes its own reference of
 * (AddRef) for as long as it uses it.
 *
 * Threads. "Window thread" below is the thread that owns the window and its composition
 * tree. Frames come from one thread at a time, as `rdx_frame_sink.h` says. The library
 * decodes, draws and reports on threads of its own, and never waits for the window thread:
 * what must happen there (a new device after one was lost) it asks its shell for through
 * rdx_presenter_windows_events.
 *
 * Order, for a shell:
 *   rdx_presenter_windows_window_display               window thread
 *   rdx_presenter_windows_create                       window thread
 *   rdx_presenter_windows_frame_sink, then rdx_viewer_session_attach_frame_sink
 *   ...
 *   rdx_presenter_windows_close                        window thread
 *   rdx_viewer_session_detach_frame_sink
 *   rdx_presenter_windows_destroy                      window thread
 *   and last the session's handle is released. */
#ifndef RDX_PRESENTER_WINDOWS_H_
#define RDX_PRESENTER_WINDOWS_H_
#include <stddef.h>
#include <stdint.h>
#include "rdx_frame_sink.h"
#ifdef __cplusplus
extern "C" {
#endif

#define RDX_PRESENTER_WINDOWS_ABI_VERSION 1u

typedef struct rdx_presenter_windows rdx_presenter_windows;

enum {
  RDX_PRESENTER_WINDOWS_OK = 0,
  RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT = 1,
  RDX_PRESENTER_WINDOWS_INVALID_STATE = 2,
  RDX_PRESENTER_WINDOWS_UNAVAILABLE = 3, /* no hardware decoder, or nothing to answer with */
  RDX_PRESENTER_WINDOWS_INTERNAL = 4,
  RDX_PRESENTER_WINDOWS_DEVICE_LOST = 5, /* the display's device is gone; see device below */
};

/* The display interface: what the portable part needs of a screen and of the surface it
   draws into. The display part implements it. `device` is called on the window thread, from
   rdx_presenter_windows_create and rdx_presenter_windows_display_changed. `resize`,
   `back_buffer`, `present` and `presented` are called on the library's render thread, never
   two at once and never while `device` runs. `wait_frame` is called on the render thread
   too, and may be waiting while `device` runs. None is called after
   rdx_presenter_windows_destroy returns, with the one exception under `release`. */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_windows_display) */
  void *context;
  /* The device frames are decoded and converted on: an ID3D11Device with video support, on
     the adapter that drives the window's monitor. The caller owns the reference it returns.
     NULL when there is none. Asked again by rdx_presenter_windows_display_changed with
     moved != 0: the display part answers with the same device while that one still works
     and still drives the window, and otherwise with a new one, whose surface it has put in
     place of the old one's before it returns. */
  void *(*device)(void *context);
  /* Makes the surface `width` by `height` pixels, the picture's size. The library holds no
     back buffer and no view of one during the call. RDX_PRESENTER_WINDOWS_OK, or another
     status of the list above. */
  int32_t (*resize)(void *context, uint32_t width, uint32_t height);
  /* The buffer to convert the next frame into: an ID3D11Texture2D of the surface, made on
     the device `device` last answered with, whose reference the caller owns. The picture
     fills all of it. NULL when there is none. */
  void *(*back_buffer)(void *context);
  /* Shows the buffer, and sets *out_present_id to a number that names this present to
     `presented`; the numbers of one surface rise. RDX_PRESENTER_WINDOWS_OK, or another
     status of the list above. */
  int32_t (*present)(void *context, uint32_t *out_present_id);
  /* The newest present that reached the screen: its number, and when it reached the glass,
     on the clock given to rdx_presenter_windows_create. Nonzero when it can say, 0 when it
     cannot (yet). The display learns this only after the fact (DXGI frame statistics), so
     the library asks after each present until it has its answer, and reports a frame as
     presented only once it has. */
  int32_t (*presented)(void *context, uint32_t *out_present_id, int64_t *out_glass_us);
  /* Waits until the surface takes another frame (its frame-latency waitable object), for
     at most `timeout_ms`. Nonzero when it does, 0 when the time ran out. The library waits
     in turns of at most 50 ms, so a surface that never takes a frame holds no thread. */
  int32_t (*wait_frame)(void *context, uint32_t timeout_ms);
  /* Optional (NULL for none). The last call the library makes: the display part frees
     `context`. Made once: by rdx_presenter_windows_destroy on the window thread, or by
     rdx_presenter_windows_create when it fails with a display whose struct_size it
     accepts. The one exception: when a function of the display has not returned two
     seconds after rdx_presenter_windows_close asked the render thread to stop, destroy
     returns without it. Once the function returns, that thread ends the pass it was in
     (which may ask `presented` once more) and then makes `release` itself, as the last
     call. */
  void (*release)(void *context);
} rdx_presenter_windows_display;

/* Fills `out_display` for a window: `window` is its HWND, and `visual` an
   IDCompositionVisual of the shell's tree on that window, below the shell's own visuals,
   which the display part gives the swap chain as content and never moves, sizes or removes.
   The swap chain has the picture's size in pixels (rdx_presenter_windows_events.picture_size
   says which), so the shell scales the visual to the rectangle it wants filled.
   `composition_device` is the device the visual was made by: an IUnknown that answers
   IDCompositionDevice or IDCompositionDevice2. The shell commits its tree itself; the
   display part commits when it set or replaced the content, always on the window thread
   (in this call's `device`, and in `release`). `now_us` is the clock that will be given to
   rdx_presenter_windows_create; the display part puts the display's own times on it.
   Nothing shows on the visual before the first frame is presented.
   The display keeps its own state and frees it through `release`; a caller that never
   passes the display to rdx_presenter_windows_create calls
   `out_display->release(out_display->context)` itself.
   RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT when a pointer is NULL, `window` is no window or
   a COM pointer is not what it should be; RDX_PRESENTER_WINDOWS_INVALID_STATE when called
   from a thread other than the window's. Window thread. */
int32_t rdx_presenter_windows_window_display(void *window, void *composition_device,
    void *visual, int64_t (*now_us)(void), rdx_presenter_windows_display *out_display);

/* What the presenter tells its shell. Optional as a whole (NULL for none). */
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_windows_events) */
  void *context;
  /* Optional (NULL for none). The picture has another size than the one before, in pixels;
     the first key frame of a session counts. It is told as the key frame arrives, before
     that frame is decoded or shown. Called from the thread that hands the sink its frames:
     hand off and return, and never call into the presenter from inside it. Not called once
     rdx_presenter_windows_close returned. */
  void (*picture_size)(void *context, uint32_t width, uint32_t height);
  /* Optional (NULL for none). The display's device is gone: a function of the display
     answered RDX_PRESENTER_WINDOWS_DEVICE_LOST, or the device stopped decoding. The library
     reports the attempt as stalled (decode_stalled) and draws nothing until the shell calls
     rdx_presenter_windows_display_changed(presenter, 1) on the window thread, which asks
     `device` again. Called once for each device that is lost, from one of the library's
     threads, under the same rules as picture_size. */
  void (*device_lost)(void *context);
} rdx_presenter_windows_events;

/* Creates a presenter that draws through `display` and stamps with `now_us`, which is the
   core's clock (rdx_viewer_now_us) and must stay callable for the life of the process.
   `display` and `events` are copied. Nothing is shown until an attempt's first frame is.
   Window thread: the library has no way to check that, so it is the caller's to keep (a
   display made by rdx_presenter_windows_window_display has checked its own thread).
   RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT for a NULL or short argument or a display without
   one of its required functions, RDX_PRESENTER_WINDOWS_UNAVAILABLE when the display has no
   device. A display it accepts is released by it when it fails. */
int32_t rdx_presenter_windows_create(const rdx_presenter_windows_display *display,
    int64_t (*now_us)(void), const rdx_presenter_windows_events *events,
    rdx_presenter_windows **out_presenter);
/* Fills `out_frame_sink` with what rdx_viewer_session_attach_frame_sink takes, the optional
   `sample` and the three attempt functions included. The presenter stands for one session
   at a time. `sample` answers for the newest 64 decoded frames of the attempt, in the
   rectangle that was in force as each was decoded: a rectangle other than that one is put
   in force, and the call answers that it cannot say. `decoders` names H.264 and, for each of
   HEVC and AV1, the codec when the presenter's device decodes its 8-bit 4:2:0 profile in
   hardware and a decoder of it opens on the device as a stream's would (a D3D11-aware decoder
   transform of the codec, which the HEVC Video Extensions or the AV1 Video Extension may not
   have installed, taking the device, the codec's input type and NV12 output on D3D11
   textures). The first call for a device opens and closes those decoders, which may take tens
   of milliseconds; later calls for the same device reuse its answer. `decoders` is what this
   call found, and the core keeps it for as long as the sink stays attached: a presenter that
   moves to another device (rdx_presenter_windows_display_changed) does not change it, so the
   core may go on offering HEVC or AV1 for a device that does not decode it. Such a frame then
   fails as a stream error does: its decoder does not open, and the frame is reported as
   failed. A frame of another codec than H.264, HEVC or AV1 (a `codec` of 0 is H.264) is a
   stream error. */
void rdx_presenter_windows_frame_sink(rdx_presenter_windows *presenter,
    rdx_frame_sink *out_frame_sink);
/* Ends the presenter's work for good: stops drawing and ends reporting and the events.
   Frames handed to the sink afterwards are dropped, and no sink call waits for the window
   thread. The frame that shows stays on the visual. It waits for the library's threads,
   each for at most two seconds. For a shell that must still detach the sink before it may
   destroy. Accepts NULL; idempotent. Window thread. */
void rdx_presenter_windows_close(rdx_presenter_windows *presenter);
/* Closes if needed and frees. The sink must be detached from its session (or never have
   been attached). Accepts NULL. Window thread. No report and no display function runs
   after it returns (but see `release`). */
void rdx_presenter_windows_destroy(rdx_presenter_windows *presenter);

/* Counts since the presenter was created, and whether a frame shows. */
typedef struct {
  uint32_t struct_size;            /* set by the caller to sizeof(rdx_presenter_windows_stats) */
  int32_t shown;                   /* a frame was presented and the window is not lost */
  uint64_t decoded;
  uint64_t presented;
  uint64_t decode_errors;
  uint64_t key_requests;
  int64_t decode_fault_onset_us;   /* when the development fault began in this attempt; 0 before */
} rdx_presenter_windows_stats;
/* Any thread. */
int32_t rdx_presenter_windows_read_stats(rdx_presenter_windows *presenter,
    rdx_presenter_windows_stats *out_stats);

/* The agent's frame grab (docs/superpowers/specs/2026-10-17-agent-mcp-design.md, "Headed
   mode"): the frame on the surface copied to memory as it was decoded, NV12, with what is
   needed to read its colour. The numbers of `matrix` are those of rdx_presenter.h: */
enum {
  RDX_PRESENTER_WINDOWS_MATRIX_BT601 = 0u,  /* also an untagged stream, and any other matrix */
  RDX_PRESENTER_WINDOWS_MATRIX_BT709 = 1u
};
typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_presenter_windows_grab), set by the library */
  uint32_t frame_id;               /* of this attempt */
  uint32_t width, height;          /* the picture's, in luma pixels */
  /* `height` rows of `width` luma bytes, row r at y + r * y_stride; then (height + 1) / 2
     rows of (width + 1) / 2 Cb, Cr byte pairs, row r at uv + r * uv_stride. */
  const uint8_t *y;
  const uint8_t *uv;
  uint32_t y_stride, uv_stride;
  uint32_t matrix;                 /* RDX_PRESENTER_WINDOWS_MATRIX_* */
  int32_t full_range;              /* 0: luma 16-235 and chroma 16-240; else 0-255 */
} rdx_presenter_windows_grab;
/* Copies the frame the surface shows, the one drawn last in this attempt, and waits up to
   `timeout_ms` for the render thread to do it, or for a first frame to be drawn when none
   is yet. *out_grab is the copy, which the caller frees with
   rdx_presenter_windows_grab_free. One grab at a time: RDX_PRESENTER_WINDOWS_INVALID_STATE
   while another call waits, and when the presenter is closed or closes during the wait.
   RDX_PRESENTER_WINDOWS_UNAVAILABLE when nothing was drawn in time (the request is
   withdrawn), RDX_PRESENTER_WINDOWS_INTERNAL when the frame could not be read. A presenter
   nobody grabs from does nothing more per render pass than read one flag. Any thread; it
   blocks, so never inside a report or an event. Not while
   rdx_presenter_windows_destroy may run: close first, which ends a waiting call. */
int32_t rdx_presenter_windows_grab_shown(rdx_presenter_windows *presenter, uint32_t timeout_ms,
    rdx_presenter_windows_grab **out_grab);
/* Frees a copy rdx_presenter_windows_grab_shown made. Accepts NULL. Any thread, also after
   the presenter is destroyed. */
void rdx_presenter_windows_grab_free(rdx_presenter_windows_grab *grab);

/* Development fault `decode_error`: from `after_ms` after each attempt's PRESENTING, every
   frame is reported as a decode error instead of being decoded. Window thread, before the
   first attempt. RDX_PRESENTER_WINDOWS_UNAVAILABLE in a library built without
   RDX_PRESENTER_DEVELOPMENT, which contains none of it. */
int32_t rdx_presenter_windows_set_decode_error_fault(rdx_presenter_windows *presenter,
    uint32_t after_ms);

/* From the display part, or from the shell on its behalf. */
/* The window is on another monitor, or its DPI changed. `moved` != 0 when another adapter
   may drive it now, and after the device_lost event: the library asks `device` again and,
   when the device is another one, lets go of everything it made on the old one, builds its
   decoder and video processor anew and asks for a key frame (request_keyframe, reason 5)
   with the next frame it is handed. With `moved` == 0 it has nothing to do: the surface
   has the picture's size, whatever the monitor's scale. Window thread. */
void rdx_presenter_windows_display_changed(rdx_presenter_windows *presenter, int32_t moved);
/* The window is gone: nothing is drawn any more, for good, and frames that still decode
   are reported as hidden. Window thread. */
void rdx_presenter_windows_display_lost(rdx_presenter_windows *presenter);

#ifdef __cplusplus
}
#endif
#endif
