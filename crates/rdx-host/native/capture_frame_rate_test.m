#import "desktop_capture.m"
#include <assert.h>
#include <stdio.h>

/* Proves the sampling rate is validated separately from the level-fit fps and applies only
   before capture begins, without Screen Recording permission or a stream. */

static void frame(void *context, const uint8_t *bytes, size_t length, size_t width,
    size_t height, size_t stride, int64_t timestamp_us) {
    (void)context; (void)bytes; (void)length; (void)width; (void)height; (void)stride;
    (void)timestamp_us;
}

static void state(void *context, rdx_desktop_capture_state value) {
    (void)context;
    (void)value;
}

int main(void) {
    @autoreleasepool {
        rdx_desktop_capture_config fast = {3840, 3840, 120};
        rdx_desktop_capture *capture = NULL;
        assert(rdx_desktop_capture_create(&fast, frame, NULL, state, NULL, &capture) ==
            RDX_DESKTOP_INVALID);
        rdx_desktop_capture_config config = {3840, 3840, 60};
        assert(rdx_desktop_capture_create(&config, frame, NULL, state, NULL, &capture) == RDX_DESKTOP_OK);
        RDXDesktopCapture *object = owner(capture);
        assert(object.captureRate == 0);
        assert(rdx_desktop_capture_set_frame_rate(capture, 0) == RDX_DESKTOP_INVALID);
        assert(rdx_desktop_capture_set_frame_rate(capture, RDX_CAPTURE_MAX_FPS + 1) == RDX_DESKTOP_INVALID);
        assert(rdx_desktop_capture_set_frame_rate(NULL, 120) == RDX_DESKTOP_INVALID);
        /* A 240 Hz display is sampled at its refresh; the level fit stays at 60. */
        assert(rdx_desktop_capture_set_frame_rate(capture, RDX_CAPTURE_MAX_FPS) == RDX_DESKTOP_OK);
        assert(object.captureRate == RDX_CAPTURE_MAX_FPS && object.config.fps == 60);
        [object setPhase:RDX_DESKTOP_RUNNING];
        assert(rdx_desktop_capture_set_frame_rate(capture, 60) == RDX_DESKTOP_BUSY);
        assert(object.captureRate == RDX_CAPTURE_MAX_FPS);
        [object setPhase:RDX_DESKTOP_IDLE];
        assert(rdx_desktop_capture_release(capture) == RDX_DESKTOP_OK);
        printf("{\"capture_frame_rate_checked\":true}\n");
    }
    return 0;
}
