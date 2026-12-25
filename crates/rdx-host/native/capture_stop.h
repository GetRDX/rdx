#ifndef RDX_CAPTURE_STOP_H
#define RDX_CAPTURE_STOP_H
#include <stdbool.h>
#include <stdint.h>

/* Serializes ScreenCaptureKit stream calls around a stop. replayd (the ScreenCaptureKit
   daemon) can crash when updateConfiguration and stopCapture run at the same time, and the
   stop's completion is then lost. So no update starts after a stop is requested, a stop
   waits for an update in flight (at most RDX_STOP_WAIT_FOR_UPDATE_MS), a stop without a
   completion is reissued once, and only then is the cleanup uncertain.
   Pure state: the capture drives it on the main thread and performs the returned actions.
   Times are monotonic milliseconds. */

#define RDX_STOP_WAIT_FOR_UPDATE_MS 500u
#define RDX_STOP_FIRST_DEADLINE_MS 3000u
#define RDX_STOP_SECOND_DEADLINE_MS 2000u

enum {
    RDX_STOP_IDLE = 0,              /* no stop requested; updates may run */
    RDX_STOP_WAITING_FOR_UPDATE = 1,
    RDX_STOP_ISSUED = 2,
    RDX_STOP_REISSUED = 3,
    RDX_STOP_REMOVING = 4,          /* the stream stopped; outputs are being removed */
    RDX_STOP_CONFIRMED = 5,
    RDX_STOP_UNCERTAIN = 6,         /* nonterminal: a late success still confirms */
};

/* Actions, as bits; at most one is returned per event. */
enum {
    RDX_STOP_ISSUE = 1u << 0,
    RDX_STOP_REISSUE = 1u << 1,
    RDX_STOP_REMOVE_OUTPUTS = 1u << 2,
    RDX_STOP_MARK_CONFIRMED = 1u << 3,
    RDX_STOP_MARK_UNCERTAIN = 1u << 4,
};

typedef enum {
    RDX_STOP_RESULT_OK = 0,
    RDX_STOP_RESULT_ENDED = 1,      /* the stream is already gone, which counts as stopped */
    RDX_STOP_RESULT_ERROR = 2,
} rdx_stop_result;

typedef enum {
    RDX_STOP_DOMAIN_NONE = 0,       /* no error */
    RDX_STOP_DOMAIN_STREAM = 1,     /* SCStreamErrorDomain */
    RDX_STOP_DOMAIN_COCOA = 2,      /* NSCocoaErrorDomain */
    RDX_STOP_DOMAIN_OTHER = 3,
} rdx_stop_domain;

typedef struct {
    uint32_t phase;
    bool updating;                  /* a configuration update is in flight */
    bool issued_updating;           /* the latest stop was issued with an update in flight */
    uint32_t attempts;              /* stops issued: 0, 1 or 2 */
    uint64_t issued_ms;
    uint64_t deadline_ms;           /* when to call rdx_capture_stop_deadline; 0 for none */
} rdx_capture_stop;

/* Errors that mean the stream already ended. A hypothesis from the hangs seen with
   replayd crashes; the capture logs every completion's domain and code. */
static inline rdx_stop_result rdx_capture_stop_classify(rdx_stop_domain domain, long code) {
    if (domain == RDX_STOP_DOMAIN_NONE) return RDX_STOP_RESULT_OK;
    /* Connection interrupted, stop in the wrong state, system stopped the stream. */
    if (domain == RDX_STOP_DOMAIN_STREAM && (code == -3805 || code == -3808 || code == -3821))
        return RDX_STOP_RESULT_ENDED;
    /* NSXPCConnectionInterrupted. */
    if (domain == RDX_STOP_DOMAIN_COCOA && code == 4097) return RDX_STOP_RESULT_ENDED;
    return RDX_STOP_RESULT_ERROR;
}

static inline uint32_t rdx_capture_stop_issue(rdx_capture_stop *stop, uint64_t now_ms) {
    stop->phase = RDX_STOP_ISSUED;
    stop->attempts = 1;
    stop->issued_updating = stop->updating;
    stop->issued_ms = now_ms;
    stop->deadline_ms = now_ms + RDX_STOP_FIRST_DEADLINE_MS;
    return RDX_STOP_ISSUE;
}

static inline uint32_t rdx_capture_stop_settle(rdx_capture_stop *stop, uint32_t phase,
    uint32_t action) {
    stop->phase = phase;
    stop->deadline_ms = 0;
    return action;
}

/* Returns whether a configuration update may start now, and if so records it in flight. */
static inline bool rdx_capture_stop_update_started(rdx_capture_stop *stop) {
    if (stop->phase != RDX_STOP_IDLE || stop->updating) return false;
    stop->updating = true;
    return true;
}

static inline uint32_t rdx_capture_stop_update_done(rdx_capture_stop *stop, uint64_t now_ms) {
    stop->updating = false;
    return stop->phase == RDX_STOP_WAITING_FOR_UPDATE ? rdx_capture_stop_issue(stop, now_ms) : 0;
}

static inline uint32_t rdx_capture_stop_requested(rdx_capture_stop *stop, uint64_t now_ms) {
    if (stop->phase != RDX_STOP_IDLE) return 0;
    if (!stop->updating) return rdx_capture_stop_issue(stop, now_ms);
    stop->phase = RDX_STOP_WAITING_FOR_UPDATE;
    stop->deadline_ms = now_ms + RDX_STOP_WAIT_FOR_UPDATE_MS;
    return 0;
}

static inline uint32_t rdx_capture_stop_deadline(rdx_capture_stop *stop, uint64_t now_ms) {
    if (stop->deadline_ms == 0 || now_ms < stop->deadline_ms) return 0;
    switch (stop->phase) {
    case RDX_STOP_WAITING_FOR_UPDATE:
        return rdx_capture_stop_issue(stop, now_ms);
    case RDX_STOP_ISSUED:
        stop->phase = RDX_STOP_REISSUED;
        stop->attempts = 2;
        stop->issued_updating = stop->updating;
        stop->issued_ms = now_ms;
        stop->deadline_ms = now_ms + RDX_STOP_SECOND_DEADLINE_MS;
        return RDX_STOP_REISSUE;
    case RDX_STOP_REISSUED:
        return rdx_capture_stop_settle(stop, RDX_STOP_UNCERTAIN, RDX_STOP_MARK_UNCERTAIN);
    default:
        return 0;
    }
}

/* The completion of stop number `attempt` (1 or 2). A success or an ended error from either
   attempt confirms the stream stopped, even after the cleanup was marked uncertain. An
   error marks it uncertain unless the reissued stop is still pending. */
static inline uint32_t rdx_capture_stop_done(rdx_capture_stop *stop, uint32_t attempt,
    rdx_stop_result result) {
    if (stop->phase != RDX_STOP_ISSUED && stop->phase != RDX_STOP_REISSUED &&
        stop->phase != RDX_STOP_UNCERTAIN)
        return 0;
    if (result != RDX_STOP_RESULT_ERROR)
        return rdx_capture_stop_settle(stop, RDX_STOP_REMOVING, RDX_STOP_REMOVE_OUTPUTS);
    if (stop->phase == RDX_STOP_UNCERTAIN || attempt < stop->attempts) return 0;
    return rdx_capture_stop_settle(stop, RDX_STOP_UNCERTAIN, RDX_STOP_MARK_UNCERTAIN);
}

/* The stream's delegate reported that it stopped. Once a stop was requested this means the
   stream is gone. Before that the caller treats it as a failure that requests the stop. */
static inline uint32_t rdx_capture_stop_delegate_stopped(rdx_capture_stop *stop) {
    if (stop->phase == RDX_STOP_IDLE || stop->phase == RDX_STOP_REMOVING ||
        stop->phase == RDX_STOP_CONFIRMED)
        return 0;
    return rdx_capture_stop_settle(stop, RDX_STOP_REMOVING, RDX_STOP_REMOVE_OUTPUTS);
}

static inline uint32_t rdx_capture_stop_outputs_removed(rdx_capture_stop *stop, bool removed) {
    if (stop->phase != RDX_STOP_REMOVING) return 0;
    return removed ? rdx_capture_stop_settle(stop, RDX_STOP_CONFIRMED, RDX_STOP_MARK_CONFIRMED)
                   : rdx_capture_stop_settle(stop, RDX_STOP_UNCERTAIN, RDX_STOP_MARK_UNCERTAIN);
}
#endif
