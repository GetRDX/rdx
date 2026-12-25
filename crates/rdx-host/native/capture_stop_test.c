#include "capture_stop.h"
#include <assert.h>
#include <stdio.h>

static rdx_capture_stop running(void) {
    rdx_capture_stop stop = {0};
    return stop;
}

/* A stop with no update in flight is issued at once and waits for its completion. */
static void stop_without_update_is_issued_at_once(void) {
    rdx_capture_stop stop = running();
    uint32_t actions = rdx_capture_stop_requested(&stop, 1000);
    assert(actions == RDX_STOP_ISSUE);
    assert(stop.phase == RDX_STOP_ISSUED && stop.attempts == 1 && !stop.issued_updating);
    assert(stop.deadline_ms == 1000 + RDX_STOP_FIRST_DEADLINE_MS);
    /* A repeated request changes nothing. */
    assert(rdx_capture_stop_requested(&stop, 1010) == 0);
    assert(stop.attempts == 1);
}

/* Rule a: no configuration update starts once a stop was requested. */
static void no_update_after_stop_requested(void) {
    rdx_capture_stop stop = running();
    assert(rdx_capture_stop_update_started(&stop));
    assert(!rdx_capture_stop_update_started(&stop));
    rdx_capture_stop_update_done(&stop, 10);
    assert(rdx_capture_stop_update_started(&stop));
    rdx_capture_stop_update_done(&stop, 20);
    rdx_capture_stop_requested(&stop, 30);
    assert(!rdx_capture_stop_update_started(&stop));
    assert(!stop.updating);
    stop = running();
    assert(rdx_capture_stop_update_started(&stop));
    rdx_capture_stop_requested(&stop, 40);
    rdx_capture_stop_update_done(&stop, 50);
    assert(!rdx_capture_stop_update_started(&stop));
}

/* Rule b: an update in flight holds the stop until it completes. */
static void update_in_flight_holds_the_stop_until_done(void) {
    rdx_capture_stop stop = running();
    assert(rdx_capture_stop_update_started(&stop));
    assert(rdx_capture_stop_requested(&stop, 1000) == 0);
    assert(stop.phase == RDX_STOP_WAITING_FOR_UPDATE && stop.attempts == 0);
    assert(stop.deadline_ms == 1000 + RDX_STOP_WAIT_FOR_UPDATE_MS);
    /* An early timer does nothing. */
    assert(rdx_capture_stop_deadline(&stop, 1100) == 0);
    assert(rdx_capture_stop_update_done(&stop, 1120) == RDX_STOP_ISSUE);
    assert(stop.phase == RDX_STOP_ISSUED && stop.attempts == 1 && !stop.issued_updating);
    assert(stop.issued_ms == 1120 && stop.deadline_ms == 1120 + RDX_STOP_FIRST_DEADLINE_MS);
}

/* Rule b: the hold is capped, so an update that never completes cannot keep the stream running. */
static void update_in_flight_holds_the_stop_at_most_the_cap(void) {
    rdx_capture_stop stop = running();
    assert(rdx_capture_stop_update_started(&stop));
    rdx_capture_stop_requested(&stop, 1000);
    assert(rdx_capture_stop_deadline(&stop, 1000 + RDX_STOP_WAIT_FOR_UPDATE_MS) == RDX_STOP_ISSUE);
    assert(stop.phase == RDX_STOP_ISSUED && stop.issued_updating);
    /* The late update completion issues nothing more. */
    assert(rdx_capture_stop_update_done(&stop, 1600) == 0);
    assert(stop.attempts == 1);
}

/* Rule c: a successful stop removes the outputs, and removal decides the cleanup. */
static void successful_stop_removes_outputs_then_confirms(void) {
    rdx_capture_stop stop = running();
    rdx_capture_stop_requested(&stop, 0);
    assert(rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_OK) == RDX_STOP_REMOVE_OUTPUTS);
    assert(stop.phase == RDX_STOP_REMOVING && stop.deadline_ms == 0);
    assert(rdx_capture_stop_outputs_removed(&stop, true) == RDX_STOP_MARK_CONFIRMED);
    assert(stop.phase == RDX_STOP_CONFIRMED);
    /* Nothing after confirmation changes it. */
    assert(rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_ERROR) == 0);
    assert(rdx_capture_stop_delegate_stopped(&stop) == 0);
    assert(stop.phase == RDX_STOP_CONFIRMED);

    stop = running();
    rdx_capture_stop_requested(&stop, 0);
    rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_OK);
    assert(rdx_capture_stop_outputs_removed(&stop, false) == RDX_STOP_MARK_UNCERTAIN);
    assert(stop.phase == RDX_STOP_UNCERTAIN);
}

/* Rule d: these errors mean the stream is already gone, which counts as stopped. */
static void ended_errors_are_classified_and_confirm(void) {
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_NONE, 0) == RDX_STOP_RESULT_OK);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_STREAM, -3805) == RDX_STOP_RESULT_ENDED);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_STREAM, -3808) == RDX_STOP_RESULT_ENDED);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_STREAM, -3821) == RDX_STOP_RESULT_ENDED);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_COCOA, 4097) == RDX_STOP_RESULT_ENDED);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_STREAM, -3801) == RDX_STOP_RESULT_ERROR);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_STREAM, 4097) == RDX_STOP_RESULT_ERROR);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_COCOA, -3805) == RDX_STOP_RESULT_ERROR);
    assert(rdx_capture_stop_classify(RDX_STOP_DOMAIN_OTHER, 4097) == RDX_STOP_RESULT_ERROR);

    rdx_capture_stop stop = running();
    rdx_capture_stop_requested(&stop, 0);
    assert(rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_ENDED) == RDX_STOP_REMOVE_OUTPUTS);
    assert(stop.phase == RDX_STOP_REMOVING);
}

/* Rule e: the delegate reporting the stream stopped while stopping is the same as rule d,
   including while the stop still waits for an update. */
static void delegate_stop_while_stopping_confirms(void) {
    rdx_capture_stop stop = running();
    rdx_capture_stop_requested(&stop, 0);
    assert(rdx_capture_stop_delegate_stopped(&stop) == RDX_STOP_REMOVE_OUTPUTS);
    assert(stop.phase == RDX_STOP_REMOVING && stop.deadline_ms == 0);
    /* The stop's own completion after that does nothing more. */
    assert(rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_OK) == 0);

    stop = running();
    rdx_capture_stop_update_started(&stop);
    rdx_capture_stop_requested(&stop, 0);
    assert(rdx_capture_stop_delegate_stopped(&stop) == RDX_STOP_REMOVE_OUTPUTS);
    assert(stop.attempts == 0);
    assert(rdx_capture_stop_update_done(&stop, 10) == 0);

    /* Before any stop request the caller handles the delegate as a failure, as before. */
    stop = running();
    assert(rdx_capture_stop_delegate_stopped(&stop) == 0);
    assert(stop.phase == RDX_STOP_IDLE);
}

/* Rule f: no completion by the first deadline reissues the stop once; the second deadline
   marks the cleanup uncertain. */
static void lost_completion_reissues_once_then_uncertain(void) {
    rdx_capture_stop stop = running();
    rdx_capture_stop_requested(&stop, 1000);
    assert(rdx_capture_stop_deadline(&stop, 4000) == RDX_STOP_REISSUE);
    assert(stop.phase == RDX_STOP_REISSUED && stop.attempts == 2);
    assert(stop.issued_ms == 4000 && stop.deadline_ms == 4000 + RDX_STOP_SECOND_DEADLINE_MS);
    assert(rdx_capture_stop_deadline(&stop, 5999) == 0);
    assert(rdx_capture_stop_deadline(&stop, 6000) == RDX_STOP_MARK_UNCERTAIN);
    assert(stop.phase == RDX_STOP_UNCERTAIN && stop.deadline_ms == 0);
    assert(rdx_capture_stop_deadline(&stop, 9000) == 0);
    /* A late success still confirms, as before. */
    assert(rdx_capture_stop_done(&stop, 2, RDX_STOP_RESULT_OK) == RDX_STOP_REMOVE_OUTPUTS);
    assert(rdx_capture_stop_outputs_removed(&stop, true) == RDX_STOP_MARK_CONFIRMED);
}

/* Rule f: the reissued stop's success or ended error confirms, and so does a late
   completion of the first one; a late error from the first one leaves the reissue pending. */
static void reissued_stop_confirms_and_first_attempt_error_waits(void) {
    rdx_capture_stop stop = running();
    rdx_capture_stop_requested(&stop, 0);
    rdx_capture_stop_deadline(&stop, RDX_STOP_FIRST_DEADLINE_MS);
    assert(rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_ERROR) == 0);
    assert(stop.phase == RDX_STOP_REISSUED);
    assert(rdx_capture_stop_done(&stop, 2, RDX_STOP_RESULT_ENDED) == RDX_STOP_REMOVE_OUTPUTS);

    stop = running();
    rdx_capture_stop_requested(&stop, 0);
    rdx_capture_stop_deadline(&stop, RDX_STOP_FIRST_DEADLINE_MS);
    assert(rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_OK) == RDX_STOP_REMOVE_OUTPUTS);

    stop = running();
    rdx_capture_stop_requested(&stop, 0);
    rdx_capture_stop_deadline(&stop, RDX_STOP_FIRST_DEADLINE_MS);
    assert(rdx_capture_stop_done(&stop, 2, RDX_STOP_RESULT_ERROR) == RDX_STOP_MARK_UNCERTAIN);
    assert(stop.phase == RDX_STOP_UNCERTAIN);
}

/* Rule g: any other error marks the cleanup uncertain at once. */
static void other_errors_mark_uncertain(void) {
    rdx_capture_stop stop = running();
    rdx_capture_stop_requested(&stop, 0);
    assert(rdx_capture_stop_done(&stop, 1, RDX_STOP_RESULT_ERROR) == RDX_STOP_MARK_UNCERTAIN);
    assert(stop.phase == RDX_STOP_UNCERTAIN && stop.deadline_ms == 0);
    /* No reissue follows an error. */
    assert(rdx_capture_stop_deadline(&stop, RDX_STOP_FIRST_DEADLINE_MS) == 0);
    assert(stop.attempts == 1);
}

int main(void) {
    stop_without_update_is_issued_at_once();
    no_update_after_stop_requested();
    update_in_flight_holds_the_stop_until_done();
    update_in_flight_holds_the_stop_at_most_the_cap();
    successful_stop_removes_outputs_then_confirms();
    ended_errors_are_classified_and_confirm();
    delegate_stop_while_stopping_confirms();
    lost_completion_reissues_once_then_uncertain();
    reissued_stop_confirms_and_first_attempt_error_waits();
    other_errors_mark_uncertain();
    printf("capture stop checks passed\n");
    return 0;
}
