#ifndef RDX_CAPTURE_REPOINT_H
#define RDX_CAPTURE_REPOINT_H
#include <stdbool.h>
#include <stdint.h>

/* Points a running capture at another display (the display-switch design, section 5,
   "Re-pointing capture"). The primary way keeps the one stream: updateContentFilter to the
   new display, then updateConfiguration with its size and sampling rate, one update at a time.
   No sample reaches the pixel or frame callback from the request until both updates completed
   and a sample presented at or after that completion arrives: that sample is the first of the
   new display, and the re-point is SHOWN with it. The fallback stops the stream through the stop
   machine and starts a new one for the display, inside the session: when an update fails, when
   no sample of the display came within RDX_REPOINT_PRIMARY_WAIT_MS of the request, or when the
   stream is already gone. A fallback without a sample within RDX_REPOINT_RESTART_WAIT_MS of its
   start has FAILED. A newer request replaces an older one; the gate then waits for the newer.
   Pure state: the capture drives it on the main thread and performs the returned actions,
   under a lock it shares with the output queue, which asks rdx_capture_repoint_sample. Times are
   monotonic milliseconds and host-clock microseconds. */

#define RDX_REPOINT_PRIMARY_WAIT_MS 500u
#define RDX_REPOINT_RESTART_WAIT_MS 1000u
/* A stream lost by itself waits this long for a re-point request, then capture ends: while a
   display remains to show, the host re-points at once; with none, the session waits as long as
   it waits without a display (the display-switch design, section 5, "Bounds"). */
#define RDX_REPOINT_LOST_WAIT_MS 2000u
#define RDX_REPOINT_NO_DISPLAY_WAIT_MS 30000u

/* SCStreamErrorDomain codes (SCStreamErrorCode). */
#define RDX_SC_ERROR_USER_DECLINED (-3801L)
#define RDX_SC_ERROR_NO_CAPTURE_SOURCE (-3815L)
#define RDX_SC_ERROR_USER_STOPPED (-3817L)

enum {
    RDX_REPOINT_NONE = 0,       /* no re-point: samples pass */
    RDX_REPOINT_FILTER = 1,     /* the content filter update is in flight */
    RDX_REPOINT_CONFIGURE = 2,  /* the configuration update is in flight */
    RDX_REPOINT_ARMED = 3,      /* both updates done: the next sample at or after armed_us shows */
    RDX_REPOINT_RESTARTING = 4, /* the fallback: the old stream stops, a new one starts */
    RDX_REPOINT_SHOWN = 5,      /* the display's first sample passed: samples pass */
    RDX_REPOINT_FAILED = 6,     /* samples are dropped until a newer request */
};

/* How the newest re-point went, or goes. */
enum { RDX_REPOINT_PATH_NONE = 0, RDX_REPOINT_PATH_FILTER = 1, RDX_REPOINT_PATH_RESTART = 2 };

/* Actions, as bits; at most one is returned per event. */
enum {
    RDX_REPOINT_UPDATE_FILTER = 1u << 0,
    RDX_REPOINT_UPDATE_CONFIGURATION = 1u << 1,
    RDX_REPOINT_RESTART = 1u << 2,
};

typedef struct {
    uint32_t phase;
    uint32_t path;
    /* The request each completion belongs to: a completion of an older request is ignored. */
    uint32_t serial;
    int64_t armed_us;
    uint64_t requested_ms;
    uint64_t deadline_ms; /* when to call rdx_capture_repoint_deadline; 0 for none */
    /* Samples of the new display's stream that the gate dropped because they were presented
       before the updates completed, since the request. For the hardware measurement. */
    uint32_t dropped_before;
    /* When a capture whose stream was lost ends unless a request came; 0 for none. */
    uint64_t lost_deadline_ms;
} rdx_capture_repoint;

static inline bool rdx_capture_repoint_is_active(const rdx_capture_repoint *repoint) {
    return repoint->phase >= RDX_REPOINT_FILTER && repoint->phase <= RDX_REPOINT_RESTARTING;
}

static inline uint32_t rdx_capture_repoint_restart(rdx_capture_repoint *repoint, uint64_t now_ms) {
    repoint->phase = RDX_REPOINT_RESTARTING;
    repoint->path = RDX_REPOINT_PATH_RESTART;
    repoint->armed_us = 0;
    repoint->deadline_ms = now_ms + RDX_REPOINT_RESTART_WAIT_MS;
    return RDX_REPOINT_RESTART;
}

/* A new request: through the stream when it runs, else by the fallback. Returns the request's
   serial in *serial. */
static inline uint32_t rdx_capture_repoint_requested(rdx_capture_repoint *repoint,
    bool stream_runs, uint64_t now_ms, uint32_t *serial) {
    repoint->serial++;
    if (serial) *serial = repoint->serial;
    repoint->requested_ms = now_ms;
    repoint->dropped_before = 0;
    repoint->lost_deadline_ms = 0;
    if (!stream_runs) return rdx_capture_repoint_restart(repoint, now_ms);
    repoint->phase = RDX_REPOINT_FILTER;
    repoint->path = RDX_REPOINT_PATH_FILTER;
    repoint->armed_us = 0;
    repoint->deadline_ms = now_ms + RDX_REPOINT_PRIMARY_WAIT_MS;
    return RDX_REPOINT_UPDATE_FILTER;
}

/* The content filter update of request `serial` completed. */
static inline uint32_t rdx_capture_repoint_filter_done(rdx_capture_repoint *repoint,
    uint32_t serial, bool ok, uint64_t now_ms) {
    if (serial != repoint->serial || repoint->phase != RDX_REPOINT_FILTER) return 0;
    if (!ok) return rdx_capture_repoint_restart(repoint, now_ms);
    repoint->phase = RDX_REPOINT_CONFIGURE;
    return RDX_REPOINT_UPDATE_CONFIGURATION;
}

/* The configuration update of request `serial` completed at done_us on the host clock. */
static inline uint32_t rdx_capture_repoint_configuration_done(rdx_capture_repoint *repoint,
    uint32_t serial, bool ok, int64_t done_us, uint64_t now_ms) {
    if (serial != repoint->serial || repoint->phase != RDX_REPOINT_CONFIGURE) return 0;
    if (!ok) return rdx_capture_repoint_restart(repoint, now_ms);
    repoint->phase = RDX_REPOINT_ARMED;
    repoint->armed_us = done_us;
    return 0;
}

/* The fallback's new stream for request `serial` started at started_us, or did not. */
static inline void rdx_capture_repoint_started(rdx_capture_repoint *repoint, uint32_t serial,
    bool ok, int64_t started_us) {
    if (serial != repoint->serial || repoint->phase != RDX_REPOINT_RESTARTING) return;
    if (!ok) {
        repoint->phase = RDX_REPOINT_FAILED;
        repoint->deadline_ms = 0;
        return;
    }
    repoint->phase = RDX_REPOINT_ARMED;
    repoint->armed_us = started_us;
}

/* A complete sample presented at presented_us: whether it may reach the callbacks. The first
   one at or after the armed time shows the display. */
static inline bool rdx_capture_repoint_sample(rdx_capture_repoint *repoint, int64_t presented_us) {
    switch (repoint->phase) {
    case RDX_REPOINT_NONE:
    case RDX_REPOINT_SHOWN:
        return true;
    case RDX_REPOINT_ARMED:
        if (presented_us >= repoint->armed_us) {
            repoint->phase = RDX_REPOINT_SHOWN;
            repoint->deadline_ms = 0;
            return true;
        }
        repoint->dropped_before++;
        return false;
    default:
        return false;
    }
}

/* The deadline passed: the primary way falls back, the fallback fails. */
static inline uint32_t rdx_capture_repoint_deadline(rdx_capture_repoint *repoint, uint64_t now_ms) {
    if (repoint->deadline_ms == 0 || now_ms < repoint->deadline_ms ||
        !rdx_capture_repoint_is_active(repoint))
        return 0;
    if (repoint->path == RDX_REPOINT_PATH_FILTER) return rdx_capture_repoint_restart(repoint, now_ms);
    repoint->phase = RDX_REPOINT_FAILED;
    repoint->deadline_ms = 0;
    return 0;
}

/* The re-point cannot go on: the display went away as its first sample passed, or capture
   stops. Nothing more passes until a newer request; a capture with no re-point is unchanged. */
static inline void rdx_capture_repoint_fail(rdx_capture_repoint *repoint) {
    if (repoint->phase == RDX_REPOINT_NONE) return;
    repoint->phase = RDX_REPOINT_FAILED;
    repoint->deadline_ms = 0;
}

/* Whether a stream that stopped by itself waits for a re-point, with `code` its
   SCStreamErrorDomain error when stream_error: only when its display went away, which
   ScreenCaptureKit says with -3815 and the system with the display offline or mirroring
   another. The person who stopped the sharing (-3817) or refused it (-3801) is never waited
   past, and any other loss of a display that is still there ends capture. */
static inline bool rdx_capture_repoint_loss_waits(bool stream_error, long code, bool display_gone) {
    if (stream_error && (code == RDX_SC_ERROR_USER_STOPPED || code == RDX_SC_ERROR_USER_DECLINED)) return false;
    return (stream_error && code == RDX_SC_ERROR_NO_CAPTURE_SOURCE) || display_gone;
}

/* Capture has no stream and waits for a re-point request from now_ms; a request ends the wait. */
static inline void rdx_capture_repoint_await_request(rdx_capture_repoint *repoint, bool display_remains,
    uint64_t now_ms) {
    repoint->lost_deadline_ms = now_ms + (display_remains ? RDX_REPOINT_LOST_WAIT_MS : RDX_REPOINT_NO_DISPLAY_WAIT_MS);
}

/* Whether the wait for a request ran out: capture ends. */
static inline bool rdx_capture_repoint_lost_expired(const rdx_capture_repoint *repoint, uint64_t now_ms) {
    return repoint->lost_deadline_ms != 0 && now_ms >= repoint->lost_deadline_ms;
}

/* The stream was lost while no stop was requested: a re-point in flight goes on by the
   fallback. Returns RDX_REPOINT_RESTART when the capture should start a new stream now. */
static inline uint32_t rdx_capture_repoint_stream_lost(rdx_capture_repoint *repoint, uint64_t now_ms) {
    if (repoint->phase == RDX_REPOINT_FILTER || repoint->phase == RDX_REPOINT_CONFIGURE ||
        repoint->phase == RDX_REPOINT_ARMED)
        return rdx_capture_repoint_restart(repoint, now_ms);
    return 0;
}
#endif
