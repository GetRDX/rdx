#include "capture_rate.h"
#include <assert.h>
#include <stdio.h>

int main(void) {
    /* A 120 Hz display on a 120 fps library samples at 120. */
    assert(rdx_capture_frame_rate(120, 120, true) == 120);
    /* The library's cap wins, and an old library (60) keeps today's rate. */
    assert(rdx_capture_frame_rate(120, 60, true) == 60);
    assert(rdx_capture_frame_rate(120, 0, true) == 60);
    /* Displays below 120 Hz stay at 60, including 90 and 100 Hz panels. */
    assert(rdx_capture_frame_rate(60, 120, true) == 60);
    assert(rdx_capture_frame_rate(90, 120, true) == 60);
    assert(rdx_capture_frame_rate(0, 120, true) == 60);
    /* A session without a WebRTC peer may sample as fast as RDX_CAPTURE_MAX_FPS: faster displays at their own
       refresh, up to that. A WebRTC session stays at its library's 120. */
    assert(rdx_capture_frame_rate(144, 240, true) == 144);
    assert(rdx_capture_frame_rate(165, 240, true) == 165);
    assert(rdx_capture_frame_rate(240, 240, true) == 240);
    assert(rdx_capture_frame_rate(360, 240, true) == 240);
    assert(rdx_capture_frame_rate(240, 120, true) == 120);
    assert(rdx_capture_frame_rate(90, 240, true) == 60);
    /* The development switch turns the high rate off. */
    assert(rdx_capture_frame_rate(120, 120, false) == 60);
    /* Each display of a host samples by its own refresh (the display-switch design, section 8,
       "A higher-refresh display selected"): above the standard rate never faster than that
       display or the library. */
    const uint32_t refreshes[] = {0, 30, 60, 90, 100, 120, 144, 165, 240, 360};
    const uint32_t libraries[] = {0, 60, 90, 120, 240, 480};
    for (size_t d = 0; d < sizeof(refreshes) / sizeof(refreshes[0]); d++) {
        for (size_t l = 0; l < sizeof(libraries) / sizeof(libraries[0]); l++) {
            uint32_t rate = rdx_capture_frame_rate(refreshes[d], libraries[l], true);
            assert(rate >= RDX_CAPTURE_STANDARD_FPS && rate <= RDX_CAPTURE_MAX_FPS);
            assert(rate == RDX_CAPTURE_STANDARD_FPS || (rate <= refreshes[d] && rate <= libraries[l]));
        }
    }
    printf("capture rate checks passed\n");
    return 0;
}
