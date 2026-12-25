#include "capture_repoint.h"
#include <assert.h>
#include <stdio.h>

/* The re-point gate of a running capture (the display-switch design, section 10, switch
   machine: "a frame is submitted between the closed feed and the first new sample"). */

static rdx_capture_repoint fresh(void) {
    rdx_capture_repoint repoint = {0};
    return repoint;
}

/* The primary way: nothing passes from the request until both updates completed, a sample
   presented before the completion is dropped, and the first one at or after it shows. */
static void primary_way_passes_only_samples_after_both_updates(void) {
    rdx_capture_repoint repoint = fresh();
    assert(rdx_capture_repoint_sample(&repoint, 10));
    uint32_t serial = 0;
    assert(rdx_capture_repoint_requested(&repoint, true, 100, &serial) == RDX_REPOINT_UPDATE_FILTER);
    assert(repoint.path == RDX_REPOINT_PATH_FILTER);
    assert(!rdx_capture_repoint_sample(&repoint, 20));
    assert(rdx_capture_repoint_filter_done(&repoint, serial, true, 150) == RDX_REPOINT_UPDATE_CONFIGURATION);
    assert(!rdx_capture_repoint_sample(&repoint, 30));
    assert(rdx_capture_repoint_configuration_done(&repoint, serial, true, 1000, 180) == 0);
    assert(repoint.phase == RDX_REPOINT_ARMED);
    assert(!rdx_capture_repoint_sample(&repoint, 999));
    assert(repoint.dropped_before == 1);
    assert(rdx_capture_repoint_sample(&repoint, 1000));
    assert(repoint.phase == RDX_REPOINT_SHOWN && repoint.deadline_ms == 0);
    assert(rdx_capture_repoint_sample(&repoint, 1001));
    /* Its deadline passing afterwards changes nothing. */
    assert(rdx_capture_repoint_deadline(&repoint, 10000) == 0);
    assert(repoint.phase == RDX_REPOINT_SHOWN);
}

/* An update that fails, a stream that is not running and a stream lost meanwhile go on by the
   fallback, which shows the first sample of its new stream. */
static void failures_go_on_by_the_fallback(void) {
    rdx_capture_repoint repoint = fresh();
    uint32_t serial = 0;
    rdx_capture_repoint_requested(&repoint, true, 100, &serial);
    assert(rdx_capture_repoint_filter_done(&repoint, serial, false, 120) == RDX_REPOINT_RESTART);
    assert(repoint.path == RDX_REPOINT_PATH_RESTART && repoint.phase == RDX_REPOINT_RESTARTING);
    assert(!rdx_capture_repoint_sample(&repoint, 200));
    rdx_capture_repoint_started(&repoint, serial, true, 5000);
    assert(!rdx_capture_repoint_sample(&repoint, 4999));
    assert(rdx_capture_repoint_sample(&repoint, 5000));
    assert(repoint.phase == RDX_REPOINT_SHOWN);

    rdx_capture_repoint_requested(&repoint, true, 6000, &serial);
    rdx_capture_repoint_filter_done(&repoint, serial, true, 6010);
    assert(rdx_capture_repoint_configuration_done(&repoint, serial, false, 0, 6020) == RDX_REPOINT_RESTART);

    assert(rdx_capture_repoint_requested(&repoint, false, 7000, &serial) == RDX_REPOINT_RESTART);
    assert(repoint.path == RDX_REPOINT_PATH_RESTART);

    rdx_capture_repoint_requested(&repoint, true, 8000, &serial);
    rdx_capture_repoint_filter_done(&repoint, serial, true, 8010);
    rdx_capture_repoint_configuration_done(&repoint, serial, true, 9000, 8020);
    assert(rdx_capture_repoint_stream_lost(&repoint, 8030) == RDX_REPOINT_RESTART);
    assert(!rdx_capture_repoint_sample(&repoint, 9500));
    /* A stream lost while nothing is re-pointed starts nothing by itself. */
    repoint = fresh();
    assert(rdx_capture_repoint_stream_lost(&repoint, 10) == 0);
}

/* No sample of the display within the primary bound falls back; none within the fallback's
   bound fails, and nothing passes until a newer request. */
static void bounds_fall_back_then_fail(void) {
    rdx_capture_repoint repoint = fresh();
    uint32_t serial = 0;
    rdx_capture_repoint_requested(&repoint, true, 1000, &serial);
    rdx_capture_repoint_filter_done(&repoint, serial, true, 1100);
    rdx_capture_repoint_configuration_done(&repoint, serial, true, 2000, 1200);
    assert(rdx_capture_repoint_deadline(&repoint, 1000 + RDX_REPOINT_PRIMARY_WAIT_MS - 1) == 0);
    assert(rdx_capture_repoint_deadline(&repoint, 1000 + RDX_REPOINT_PRIMARY_WAIT_MS) == RDX_REPOINT_RESTART);
    uint64_t restarted = 1000 + RDX_REPOINT_PRIMARY_WAIT_MS;
    assert(rdx_capture_repoint_deadline(&repoint, restarted + RDX_REPOINT_RESTART_WAIT_MS - 1) == 0);
    assert(rdx_capture_repoint_deadline(&repoint, restarted + RDX_REPOINT_RESTART_WAIT_MS) == 0);
    assert(repoint.phase == RDX_REPOINT_FAILED);
    assert(!rdx_capture_repoint_sample(&repoint, 999999));
    rdx_capture_repoint_started(&repoint, serial, true, 1);
    assert(repoint.phase == RDX_REPOINT_FAILED);
    /* A new stream that could not start fails at once. */
    rdx_capture_repoint_requested(&repoint, false, 3000, &serial);
    rdx_capture_repoint_started(&repoint, serial, false, 0);
    assert(repoint.phase == RDX_REPOINT_FAILED);
}

/* A newer request replaces an older one: the older one's completions are ignored. */
static void the_newest_request_wins(void) {
    rdx_capture_repoint repoint = fresh();
    uint32_t first = 0, second = 0;
    rdx_capture_repoint_requested(&repoint, true, 100, &first);
    rdx_capture_repoint_requested(&repoint, true, 110, &second);
    assert(first != second);
    assert(rdx_capture_repoint_filter_done(&repoint, first, true, 120) == 0);
    assert(repoint.phase == RDX_REPOINT_FILTER);
    assert(rdx_capture_repoint_filter_done(&repoint, second, true, 130) == RDX_REPOINT_UPDATE_CONFIGURATION);
    assert(rdx_capture_repoint_configuration_done(&repoint, first, true, 140, 140) == 0);
    assert(repoint.phase == RDX_REPOINT_CONFIGURE);
    rdx_capture_repoint_started(&repoint, first, true, 150);
    assert(repoint.phase == RDX_REPOINT_CONFIGURE);
}

/* A re-point that cannot go on passes nothing more until a newer request, which goes on as
   usual; a capture never re-pointed is left passing. */
static void a_failed_repoint_waits_for_a_newer_request(void) {
    rdx_capture_repoint repoint = fresh();
    rdx_capture_repoint_fail(&repoint);
    assert(rdx_capture_repoint_sample(&repoint, 10));
    uint32_t serial = 0;
    rdx_capture_repoint_requested(&repoint, false, 100, &serial);
    rdx_capture_repoint_started(&repoint, serial, true, 200);
    assert(rdx_capture_repoint_sample(&repoint, 200));
    rdx_capture_repoint_fail(&repoint);
    assert(repoint.phase == RDX_REPOINT_FAILED && repoint.deadline_ms == 0);
    assert(!rdx_capture_repoint_sample(&repoint, 300));
    assert(rdx_capture_repoint_requested(&repoint, true, 400, &serial) == RDX_REPOINT_UPDATE_FILTER);
    rdx_capture_repoint_filter_done(&repoint, serial, true, 410);
    rdx_capture_repoint_configuration_done(&repoint, serial, true, 420, 420);
    assert(rdx_capture_repoint_sample(&repoint, 420));
}

/* The display-switch design, section 5, "A display that changes under the session": a stream
   lost with its display waits for the re-point to another, and one the person stopped sharing,
   refused, or lost while its display is still there ends capture. */
static void only_a_display_that_went_away_waits_for_a_repoint(void) {
    assert(rdx_capture_repoint_loss_waits(true, RDX_SC_ERROR_NO_CAPTURE_SOURCE, false));
    assert(rdx_capture_repoint_loss_waits(true, -3821, true));
    assert(rdx_capture_repoint_loss_waits(false, 0, true));
    assert(!rdx_capture_repoint_loss_waits(true, RDX_SC_ERROR_USER_STOPPED, false));
    assert(!rdx_capture_repoint_loss_waits(true, RDX_SC_ERROR_USER_STOPPED, true));
    assert(!rdx_capture_repoint_loss_waits(true, RDX_SC_ERROR_USER_DECLINED, true));
    assert(!rdx_capture_repoint_loss_waits(true, -3805, false));
    assert(!rdx_capture_repoint_loss_waits(true, -3821, false));
    assert(!rdx_capture_repoint_loss_waits(false, -3815, false));
    assert(!rdx_capture_repoint_loss_waits(false, 0, false));
}

/* A capture without a stream waits a bounded time for a request: briefly while a display
   remains, as long as the session waits without one otherwise; a request ends the wait. */
static void a_lost_stream_waits_a_bounded_time_for_a_request(void) {
    rdx_capture_repoint repoint = fresh();
    assert(!rdx_capture_repoint_lost_expired(&repoint, 1000000));
    rdx_capture_repoint_await_request(&repoint, true, 100);
    assert(!rdx_capture_repoint_lost_expired(&repoint, 100 + RDX_REPOINT_LOST_WAIT_MS - 1));
    assert(rdx_capture_repoint_lost_expired(&repoint, 100 + RDX_REPOINT_LOST_WAIT_MS));
    rdx_capture_repoint_await_request(&repoint, false, 100);
    assert(!rdx_capture_repoint_lost_expired(&repoint, 100 + RDX_REPOINT_NO_DISPLAY_WAIT_MS - 1));
    assert(rdx_capture_repoint_lost_expired(&repoint, 100 + RDX_REPOINT_NO_DISPLAY_WAIT_MS));
    rdx_capture_repoint_await_request(&repoint, true, 100);
    uint32_t serial = 0;
    rdx_capture_repoint_requested(&repoint, false, 200, &serial);
    assert(!rdx_capture_repoint_lost_expired(&repoint, 1000000));
}

int main(void) {
    primary_way_passes_only_samples_after_both_updates();
    failures_go_on_by_the_fallback();
    bounds_fall_back_then_fail();
    the_newest_request_wins();
    a_failed_repoint_waits_for_a_newer_request();
    only_a_display_that_went_away_waits_for_a_repoint();
    a_lost_stream_waits_a_bounded_time_for_a_request();
    printf("capture repoint checks passed\n");
    return 0;
}
