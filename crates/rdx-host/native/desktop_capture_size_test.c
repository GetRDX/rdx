#include "capture_size_rules.h"
#include <assert.h>
#include <limits.h>
#include <stdio.h>

static void expect_size(uint32_t width, uint32_t height,
    rdx_desktop_capture_config config, uint32_t expected_width, uint32_t expected_height) {
    rdx_capture_size result = {0};
    assert(rdx_capture_size_fit(width, height, &config, &result));
    assert(result.width == expected_width && result.height == expected_height);
    assert(result.width <= width && result.height <= height);
    assert(result.width <= config.max_width && result.height <= config.max_height);
    assert(result.width >= 2 && result.height >= 2);
    assert(result.width <= 4096 && result.height <= 4096);
    assert(result.width % 2 == 0 && result.height % 2 == 0);
    uint64_t blocks = ((result.width + 15u) / 16u) * ((result.height + 15u) / 16u);
    assert(blocks <= RDX_CAPTURE_MAX_FRAME_BLOCKS &&
        blocks * config.fps <= RDX_CAPTURE_MAX_BLOCK_RATE);
    uint64_t horizontal = (uint64_t)result.width * height;
    uint64_t vertical = (uint64_t)result.height * width;
    uint64_t error = horizontal > vertical ? horizontal - vertical : vertical - horizontal;
    assert(error < 2 * (uint64_t)(width > height ? width : height));
}

static void expect_failure(uint32_t width, uint32_t height,
    rdx_desktop_capture_config config) {
    rdx_capture_size result = {123, 456};
    assert(!rdx_capture_size_fit(width, height, &config, &result));
    assert(result.width == 123 && result.height == 456);
}

static void expect_viewport(uint32_t width, uint32_t height, uint32_t box_width,
    uint32_t box_height, uint32_t expected_width, uint32_t expected_height) {
    const rdx_desktop_capture_config config = {3840, 3840, 60};
    rdx_capture_size result = {0};
    assert(rdx_capture_size_for_viewport(width, height, box_width, box_height, &config, &result));
    printf("{\"display\":\"%ux%u\",\"viewer_box\":\"%ux%u\",\"capture\":\"%ux%u\"}\n",
        width, height, box_width, box_height, result.width, result.height);
    assert(result.width == expected_width && result.height == expected_height);
    rdx_capture_size native = {0};
    assert(rdx_capture_size_fit(width, height, &config, &native));
    assert(result.width <= native.width && result.height <= native.height);
}

static void expect_viewport_failure(uint32_t width, uint32_t height, uint32_t box_width,
    uint32_t box_height) {
    const rdx_desktop_capture_config config = {3840, 3840, 60};
    rdx_capture_size result = {123, 456};
    assert(!rdx_capture_size_for_viewport(width, height, box_width, box_height, &config, &result));
    assert(result.width == 123 && result.height == 456);
}

static void viewport_checks(void) {
    /* A 3456x2234 Retina display watched from 1080p, 1440p, and Retina viewers. */
    expect_viewport(3456, 2234, 0, 0, 3456, 2234);
    expect_viewport(3456, 2234, 1236, 800, 1236, 798);
    expect_viewport(3456, 2234, 1920, 1080, 1670, 1080);
    expect_viewport(3456, 2234, 1920, 1032, 1596, 1032);
    expect_viewport(3456, 2234, 2560, 1440, 2226, 1440);
    expect_viewport(3456, 2234, 2560, 1392, 2152, 1392);
    expect_viewport(3456, 2234, 3456, 2100, 3248, 2100);
    expect_viewport(3456, 2234, 3456, 2234, 3456, 2234);
    /* Never upscaled and never above the creation bound. */
    expect_viewport(3456, 2234, 16384, 16384, 3456, 2234);
    expect_viewport(1920, 1080, 3840, 2160, 1920, 1080);
    expect_viewport(5120, 2880, 16384, 16384, 3840, 2160);
    /* The fitted long edge stays at least 960, or native when the display is smaller. */
    expect_viewport(3456, 2234, 480, 300, 960, 620);
    expect_viewport(3456, 2234, 1, 1, 960, 620);
    expect_viewport(3456, 2234, 16384, 1, 960, 620);
    expect_viewport(3456, 2234, 1, 16384, 960, 620);
    expect_viewport(3456, 2234, 960, 620, 960, 620);
    expect_viewport(2234, 3456, 300, 480, 620, 960);
    expect_viewport(800, 600, 100, 100, 800, 600);
    expect_viewport(3456, 2234, UINT32_MAX, UINT32_MAX, 3456, 2234);
    expect_viewport_failure(3456, 2234, 0, 800);
    expect_viewport_failure(3456, 2234, 1236, 0);
    expect_viewport_failure(1, 2234, 1236, 800);
    rdx_capture_size unchanged = {123, 456};
    assert(!rdx_capture_size_for_viewport(3456, 2234, 1236, 800, NULL, &unchanged));
    assert(unchanged.width == 123 && unchanged.height == 456);
}

/* "Size composition": the viewer's box under the quality scale. The capture never exceeds the viewer's box, native
   or the scaled display, except where the floor holds the long edge at 960, and the composed box is what capture is
   given: fitting it as a viewer's box yields the same capture. */
static void expect_quality(uint32_t width, uint32_t height, uint32_t box_width, uint32_t box_height,
    uint32_t permille, uint32_t expected_width, uint32_t expected_height) {
    const rdx_desktop_capture_config config = {RDX_CAPTURE_SESSION_MAX_EDGE, RDX_CAPTURE_SESSION_MAX_EDGE, 60};
    rdx_capture_size box = {0}, result = {0};
    assert(rdx_capture_size_for_quality(width, height, box_width, box_height, permille, &config, &box, &result));
    printf("{\"display\":\"%ux%u\",\"viewer_box\":\"%ux%u\",\"scale_permille\":%u,\"capture\":\"%ux%u\"}\n",
        width, height, box_width, box_height, permille, result.width, result.height);
    assert(result.width == expected_width && result.height == expected_height);
    rdx_capture_size native = {0}, viewer = {0}, again = {0};
    assert(rdx_capture_size_fit(width, height, &config, &native));
    assert(result.width <= native.width && result.height <= native.height);
    assert(rdx_capture_size_for_viewport(width, height, box_width, box_height, &config, &viewer));
    assert(result.width <= viewer.width && result.height <= viewer.height);
    uint32_t long_edge = result.width > result.height ? result.width : result.height;
    uint32_t source_long = width > height ? width : height;
    uint32_t floor_long = source_long < RDX_VIEWPORT_MIN_LONG_EDGE ? source_long : RDX_VIEWPORT_MIN_LONG_EDGE;
    assert(long_edge + 2 >= floor_long);
    uint64_t scaled_long = (uint64_t)source_long * permille / 1000;
    assert(long_edge <= scaled_long || long_edge <= floor_long);
    assert(rdx_capture_size_for_viewport(width, height, box.width, box.height, &config, &again));
    assert(again.width == result.width && again.height == result.height);
}

static void expect_quality_failure(uint32_t width, uint32_t height, uint32_t box_width, uint32_t box_height,
    uint32_t permille) {
    const rdx_desktop_capture_config config = {RDX_CAPTURE_SESSION_MAX_EDGE, RDX_CAPTURE_SESSION_MAX_EDGE, 60};
    rdx_capture_size box = {12, 34}, result = {123, 456};
    assert(!rdx_capture_size_for_quality(width, height, box_width, box_height, permille, &config, &box, &result));
    assert(box.width == 12 && box.height == 34 && result.width == 123 && result.height == 456);
}

static void quality_checks(void) {
    /* The full scale leaves the viewer's box, native included, as it is. */
    expect_quality(3456, 2234, 0, 0, 1000, 3456, 2234);
    expect_quality(3456, 2234, 1236, 800, 1000, 1236, 798);
    expect_quality(3456, 2234, 2560, 1440, 1000, 2226, 1440);
    /* Half the native long edge: the step the spec measures (3456x2234 and 1728x1117). */
    expect_quality(3456, 2234, 0, 0, 500, 1728, 1116);
    expect_quality(3456, 2234, 2560, 1440, 500, 1728, 1116);
    expect_quality(2234, 3456, 0, 0, 500, 1116, 1728);
    /* Per axis the smaller of the two: the viewer's box still binds its own axis. */
    expect_quality(3456, 2234, 1920, 1080, 500, 1670, 1080);
    expect_quality(3456, 2234, 1236, 800, 500, 1236, 798);
    /* A display above the creation bound scales from native, and the bound still holds. */
    expect_quality(5120, 2880, 0, 0, 500, 2560, 1440);
    expect_quality(5120, 2880, 0, 0, 1000, 3840, 2160);
    /* The floor holds however small the scale, and a scaled edge below one pixel asks for no native size. */
    expect_quality(3456, 2234, 0, 0, 1, 960, 620);
    expect_quality(3456, 2234, 0, 0, 278, 960, 620);
    expect_quality(1920, 800, 0, 0, 1, 960, 400);
    expect_quality(800, 600, 0, 0, 1, 800, 600);
    expect_quality_failure(3456, 2234, 0, 0, 0);
    expect_quality_failure(3456, 2234, 0, 0, 1001);
    expect_quality_failure(3456, 2234, 0, 800, 500);
    expect_quality_failure(1, 2234, 0, 0, 500);
}

/* Each display of a host is fitted from its own native pixels into the viewer's box (the
   display-switch design, section 8, "Displays of different scale"): never above that display's
   native fit, and within the box unless the 960 floor holds it up. */
static void per_display_checks(void) {
    const rdx_desktop_capture_config config = {3840, 3840, 60};
    const uint32_t displays[][2] = {{3456, 2234}, {2560, 1440}, {1920, 1080}, {1440, 2560},
        {3840, 2160}, {1280, 800}, {5120, 2880}};
    const uint32_t boxes[][2] = {{0, 0}, {1236, 800}, {1920, 1080}, {2560, 1392}, {800, 1236}};
    for (size_t d = 0; d < sizeof(displays) / sizeof(displays[0]); d++) {
        rdx_capture_size native = {0};
        assert(rdx_capture_size_fit(displays[d][0], displays[d][1], &config, &native));
        for (size_t b = 0; b < sizeof(boxes) / sizeof(boxes[0]); b++) {
            rdx_capture_size fit = {0};
            assert(rdx_capture_size_for_viewport(displays[d][0], displays[d][1], boxes[b][0],
                boxes[b][1], &config, &fit));
            assert(fit.width <= native.width && fit.height <= native.height);
            uint32_t long_edge = fit.width > fit.height ? fit.width : fit.height;
            int within = boxes[b][0] == 0 || (fit.width <= boxes[b][0] && fit.height <= boxes[b][1]);
            assert(within || long_edge == 960);
        }
    }
}

int main(void) {
    viewport_checks();
    per_display_checks();
    quality_checks();
    const rdx_desktop_capture_config desktop = {3840, 3840, 30};
    expect_size(1728, 1117, desktop, 1728, 1116);
    expect_size(1920, 1200, desktop, 1920, 1200);
    expect_size(3024, 1964, desktop, 3024, 1964);
    expect_size(3456, 2234, desktop, 3456, 2234);
    expect_size(5120, 2880, desktop, 3840, 2160);
    expect_size(6016, 3384, desktop, 3840, 2160);
    expect_size(2880, 5120, desktop, 2160, 3840);
    expect_size(3840, 2160, desktop, 3840, 2160);
    expect_size(3840, 2400, desktop, 3840, 2400);
    /* The session captures at 60 frames per second. */
    const rdx_desktop_capture_config desktop60 = {3840, 3840, 60};
    expect_size(1728, 1117, desktop60, 1728, 1116);
    expect_size(1920, 1080, desktop60, 1920, 1080);
    expect_size(2560, 1440, desktop60, 2560, 1440);
    expect_size(3024, 1964, desktop60, 3024, 1964);
    expect_size(3456, 2234, desktop60, 3456, 2234);
    expect_size(5120, 2880, desktop60, 3840, 2160);
    expect_size(6016, 3384, desktop60, 3840, 2160);
    expect_size(2880, 5120, desktop60, 2160, 3840);
    expect_size(2048, 1024, (rdx_desktop_capture_config){2048, 1200, 30}, 2048, 1024);
    expect_size(1080, 1920, (rdx_desktop_capture_config){1200, 1920, 30}, 1080, 1920);
    expect_size(3840, 2160, (rdx_desktop_capture_config){1920, 1200, 30}, 1920, 1080);
    expect_size(3840, 2160, (rdx_desktop_capture_config){3840, 3840, 60}, 3840, 2160);
    /* Level 6.2 carries 3840x2400 whole at 60, and a square display up to the creation bound. */
    expect_size(3840, 2400, (rdx_desktop_capture_config){3840, 3840, 60}, 3840, 2400);
    expect_size(3840, 3840, (rdx_desktop_capture_config){3840, 3840, 60}, 3840, 3840);
    expect_size(2, 2, desktop, 2, 2);
    expect_size(3, 3, desktop, 2, 2);
    expect_size(3, 2, desktop, 2, 2);
    expect_size(2, 3, desktop, 2, 2);
    expect_size(1117, 1728, (rdx_desktop_capture_config){1200, 1920, 30}, 1116, 1728);
    expect_size(640, 480, desktop, 640, 480);
    expect_size(8192, 4, (rdx_desktop_capture_config){8192, 4, 60}, 4096, 2);
    expect_size(4, 8192, (rdx_desktop_capture_config){4, 8192, 60}, 2, 4096);
    expect_size(4096, 2, (rdx_desktop_capture_config){8192, 2, 60}, 4096, 2);
    expect_failure(8192, 2, (rdx_desktop_capture_config){8192, 2, 60});
    expect_failure(2, 8192, (rdx_desktop_capture_config){2, 8192, 60});
    expect_size(UINT32_MAX, UINT32_MAX, (rdx_desktop_capture_config){8192, 2048, 1}, 2048, 2048);
    expect_failure(UINT32_MAX, 2, desktop);
    expect_failure(2, UINT32_MAX, desktop);
    expect_failure(0, 720, desktop);
    expect_failure(1280, 0, desktop);
    expect_failure(1, 720, desktop);
    expect_failure(1280, 1, desktop);
    expect_failure(1280, 720, (rdx_desktop_capture_config){1, 720, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){1280, 1, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){0, 720, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){1280, 0, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){8193, 720, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){1280, 8193, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){8192, 8192, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){UINT32_MAX, UINT32_MAX, 30});
    expect_failure(1280, 720, (rdx_desktop_capture_config){1280, 720, 0});
    expect_failure(1280, 720, (rdx_desktop_capture_config){1280, 720, 61});
    expect_failure(1280, 720, (rdx_desktop_capture_config){1280, 720, UINT32_MAX});
    rdx_capture_size unchanged = {123, 456};
    assert(!rdx_capture_size_fit(1280, 720, NULL, &unchanged));
    assert(unchanged.width == 123 && unchanged.height == 456);
    assert(!rdx_capture_size_fit(1280, 720, &desktop, NULL));
    puts("capture size checks passed");
    return 0;
}
