#import "desktop_capture.m"
#include <assert.h>
#include <stdio.h>

/* Proves that sizing capture to a viewer keeps the input geometry, including its revision,
   without Screen Recording permission: the capture object is put in RUNNING by hand with
   the main display's geometry and no stream. */

static void frame(void *context, const uint8_t *bytes, size_t length, size_t width,
    size_t height, size_t stride, int64_t timestamp_us) {
    (void)context; (void)bytes; (void)length; (void)width; (void)height; (void)stride;
    (void)timestamp_us;
}

static void state(void *context, rdx_desktop_capture_state value) {
    (void)context;
    (void)value;
}

static BOOL same_geometry(rdx_desktop_geometry left, rdx_desktop_geometry right) {
    return left.display_id == right.display_id && left.pixel_width == right.pixel_width &&
        left.pixel_height == right.pixel_height && left.revision == right.revision &&
        left.x == right.x && left.y == right.y && left.width == right.width &&
        left.height == right.height && left.rotation == right.rotation;
}

static rdx_capture_size expected(rdx_desktop_geometry geometry, uint32_t width, uint32_t height) {
    rdx_desktop_capture_config config = {3840, 3840, 60};
    rdx_capture_size size = {0};
    assert(rdx_capture_size_for_viewport(geometry.pixel_width, geometry.pixel_height, width,
        height, &config, &size));
    return size;
}

int main(void) {
    @autoreleasepool {
        rdx_desktop_capture_config config = {3840, 3840, 60};
        rdx_desktop_capture *capture = NULL;
        assert(rdx_desktop_capture_create(&config, frame, NULL, state, NULL, &capture) == RDX_DESKTOP_OK);
        RDXDesktopCapture *object = owner(capture);

        /* A box requested before the display is known is kept for the stream's creation. */
        assert(rdx_desktop_capture_set_max_size(capture, 1236, 800) == RDX_DESKTOP_OK);
        assert(object.requestedSize.width == 0 && object.viewportWidth == 1236);

        CGDirectDisplayID display = CGMainDisplayID();
        uint32_t width = 0, height = 0;
        assert(rdx_desktop_display_pixels(display, &width, &height));
        CGRect bounds = CGDisplayBounds(display);
        rdx_desktop_geometry geometry = {
            .display_id = display, .pixel_width = width, .pixel_height = height, .revision = 42,
            .x = bounds.origin.x, .y = bounds.origin.y, .width = bounds.size.width,
            .height = bounds.size.height, .rotation = CGDisplayRotation(display),
        };
        object.geometry = geometry;
        [object setPhase:RDX_DESKTOP_RUNNING];

        rdx_desktop_geometry before = {0}, after = {0};
        assert(rdx_desktop_capture_get_geometry(capture, &before) == RDX_DESKTOP_OK);
        assert(same_geometry(before, geometry));
        const uint32_t boxes[][2] = {{1236, 800}, {1920, 1032}, {0, 0}, {480, 300}, {16384, 16384}};
        for (size_t i = 0; i < sizeof(boxes) / sizeof(boxes[0]); i++) {
            assert(rdx_desktop_capture_set_max_size(capture, boxes[i][0], boxes[i][1]) == RDX_DESKTOP_OK);
            rdx_capture_size size = expected(geometry, boxes[i][0], boxes[i][1]);
            assert(object.requestedSize.width == size.width && object.requestedSize.height == size.height);
            assert(!object.configurationUpdating);
            assert(rdx_desktop_capture_get_geometry(capture, &after) == RDX_DESKTOP_OK);
            assert(same_geometry(after, before) && after.revision == 42);
            assert(same_geometry(object.geometry, geometry));
        }

        rdx_capture_size kept = object.requestedSize;
        assert(rdx_desktop_capture_set_max_size(capture, 0, 800) == RDX_DESKTOP_INVALID);
        assert(rdx_desktop_capture_set_max_size(capture, 1236, 0) == RDX_DESKTOP_INVALID);
        assert(rdx_desktop_capture_set_max_size(NULL, 1236, 800) == RDX_DESKTOP_INVALID);
        assert(object.requestedSize.width == kept.width && object.requestedSize.height == kept.height);
        __block uint32_t offMain = RDX_DESKTOP_OK;
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
            offMain = rdx_desktop_capture_set_max_size(capture, 1236, 800);
            dispatch_semaphore_signal(done);
        });
        dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
        assert(offMain == RDX_DESKTOP_WRONG_THREAD);

        [object setPhase:RDX_DESKTOP_IDLE];
        assert(rdx_desktop_capture_release(capture) == RDX_DESKTOP_OK);
        printf("{\"display\":\"%ux%u\",\"geometry_revision_kept\":true}\n", width, height);
    }
    return 0;
}
