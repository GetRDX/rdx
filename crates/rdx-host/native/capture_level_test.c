#include "capture_level.h"
#include "capture_size_rules.h"
#include <assert.h>
#include <stdio.h>

static uint64_t blocks_of(uint32_t width, uint32_t height) {
    return ((uint64_t)width + 15u) / 16u * (((uint64_t)height + 15u) / 16u);
}

/* The rate is the highest at or below fps whose macroblock rate stays within level 6.2. */
static void expect_rate(uint32_t width, uint32_t height, uint32_t fps, uint32_t expected) {
    uint32_t rate = rdx_capture_level_fps(width, height, fps);
    assert(rate == expected);
    assert(rate <= fps);
    if (rate < fps) {
        assert(blocks_of(width, height) * rate <= RDX_CAPTURE_MAX_BLOCK_RATE);
        assert(blocks_of(width, height) * (rate + 1) > RDX_CAPTURE_MAX_BLOCK_RATE);
    }
}

int main(void) {
    /* The common sizes keep the display's rate: a 120 Hz Retina display is not lowered, and 4K and 5K fit at 240. */
    expect_rate(1920, 1080, 240, 240);
    expect_rate(3456, 2234, 120, 120);
    expect_rate(3456, 2234, 240, 240);
    expect_rate(3840, 2160, 240, 240);
    expect_rate(5120, 2880, 240, 240);
    /* Larger pictures keep their size and lose rate: 6K at 209, 8K at 128, level 6.2's largest frame at 120. */
    expect_rate(6016, 3384, 240, 209);
    expect_rate(7680, 4320, 240, 128);
    expect_rate(8192, 4352, 240, 120);
    /* A rate the picture fits at is kept. */
    expect_rate(7680, 4320, 120, 120);
    /* Nothing to bound: no rate, or no picture. */
    expect_rate(1920, 1080, 0, 0);
    expect_rate(0, 1080, 240, 240);
    /* A picture beyond what one frame a second may carry still gets one frame a second. */
    assert(rdx_capture_level_fps(UINT32_MAX, UINT32_MAX, 240) == 1);
    /* Every size a host captures (fitted at the standard 60 frames a second, at most 3840 a side) keeps every
       sampling rate up to 240, so a fast display is never sampled below its refresh for the level. */
    const rdx_desktop_capture_config config = {RDX_CAPTURE_SESSION_MAX_EDGE, RDX_CAPTURE_SESSION_MAX_EDGE, 60};
    const uint32_t displays[][2] = {{3456, 2234}, {2560, 1440}, {1920, 1080}, {1440, 2560}, {3840, 2160},
        {3840, 2400}, {3840, 3840}, {5120, 2880}, {6016, 3384}, {7680, 4320}, {3440, 1440}, {1280, 800}};
    const uint32_t rates[] = {60, 75, 120, 144, 165, 240};
    for (size_t d = 0; d < sizeof(displays) / sizeof(displays[0]); d++) {
        rdx_capture_size fit = {0, 0};
        assert(rdx_capture_size_fit(displays[d][0], displays[d][1], &config, &fit));
        for (size_t r = 0; r < sizeof(rates) / sizeof(rates[0]); r++) {
            assert(rdx_capture_level_fps(fit.width, fit.height, rates[r]) == rates[r]);
        }
    }
    puts("capture level checks passed");
    return 0;
}
