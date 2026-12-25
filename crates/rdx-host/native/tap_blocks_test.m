/* The Core Audio tap's sound as capture hands it on (tap_blocks.h, issue 171), driven with
   synthetic IO buffers: no tap, no device and no permission. */
#include "tap_blocks.h"
#include <assert.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { MAX_BLOCKS = 256 };

typedef struct {
    int16_t samples[MAX_BLOCKS][960];
    int64_t timestamps[MAX_BLOCKS];
    size_t count;
} received;

static void sink(void *context, const int16_t *samples, size_t sample_count, int64_t timestamp_us) {
    received *blocks = context;
    assert(sample_count == 960);
    assert(blocks->count < MAX_BLOCKS);
    memcpy(blocks->samples[blocks->count], samples, sizeof(blocks->samples[0]));
    blocks->timestamps[blocks->count] = timestamp_us;
    blocks->count++;
}

static AudioStreamBasicDescription float_format(double rate, int planar, uint32_t channels) {
    uint32_t bytes = (uint32_t)sizeof(float) * (planar ? 1u : channels);
    AudioStreamBasicDescription format = {
        .mSampleRate = rate, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked |
            (planar ? kAudioFormatFlagIsNonInterleaved : 0),
        .mBytesPerPacket = bytes, .mFramesPerPacket = 1, .mBytesPerFrame = bytes,
        .mChannelsPerFrame = channels, .mBitsPerChannel = 32,
    };
    return format;
}

/* One interleaved stereo buffer list over samples, frames long. */
typedef struct {
    AudioBufferList list;
    AudioBuffer second;
} two_buffers;

static two_buffers interleaved(float *samples, uint32_t frames) {
    two_buffers buffers = {0};
    buffers.list.mNumberBuffers = 1;
    buffers.list.mBuffers[0] = (AudioBuffer){2, frames * 2 * (uint32_t)sizeof(float), samples};
    return buffers;
}

static two_buffers planar(float *left, float *right, uint32_t frames) {
    two_buffers buffers = {0};
    buffers.list.mNumberBuffers = 2;
    buffers.list.mBuffers[0] = (AudioBuffer){1, frames * (uint32_t)sizeof(float), left};
    buffers.second = (AudioBuffer){1, frames * (uint32_t)sizeof(float), right};
    return buffers;
}

static int64_t micros(double seconds) { return (int64_t)llround(seconds * 1e6); }

/* 48 kHz in IO buffers of 512 frames, whose host times run 100 ppm fast against their sample
   times (a device clock against the host's): each 10 ms block is the IO buffers' samples in
   order, as PCM16, stamped with its first sample's time measured from the IO buffer that
   holds it, so the stamps follow the host clock and do not drift with the frame count. */
static void blocks_follow_the_io_buffers_host_times(void) {
    AudioStreamBasicDescription format = float_format(48000, 0, 2);
    rdx_tap_blocks *blocks = rdx_tap_blocks_create(&format);
    assert(blocks);
    static received got;
    memset(&got, 0, sizeof(got));
    const double start = 7.0, scale = 1.0 + 100e-6;
    static float samples[512 * 2];
    for (size_t frame = 0; frame < 512; frame++) {
        samples[frame * 2] = 0.5f;
        samples[frame * 2 + 1] = -0.25f;
    }
    for (uint32_t chunk = 0; chunk < 20; chunk++) {
        two_buffers buffers = interleaved(samples, 512);
        double first = chunk * 512.0;
        int64_t host = micros(start + first / 48000.0 * scale);
        assert(rdx_tap_blocks_push(blocks, &buffers.list, 512, host, 1000.0 + first, sink, &got) ==
            RDX_TAP_BLOCKS_OK);
    }
    assert(got.count == 20 * 512 / 480);
    for (size_t index = 0; index < got.count; index++) {
        double first = index * 480.0;
        double chunk = floor(first / 512.0) * 512.0;
        double expected = (start + chunk / 48000.0 * scale + (first - chunk) / 48000.0) * 1e6;
        assert(fabs((double)got.timestamps[index] - expected) <= 1.0);
        for (size_t frame = 0; frame < 480; frame++) {
            assert(abs(got.samples[index][frame * 2] - 16384) <= 2);
            assert(abs(got.samples[index][frame * 2 + 1] + 8192) <= 2);
        }
    }
    rdx_tap_blocks_destroy(blocks);
}

/* Planar (non-interleaved) input lands left in the even samples and right in the odd. */
static void planar_input_keeps_its_channels(void) {
    AudioStreamBasicDescription format = float_format(48000, 1, 2);
    rdx_tap_blocks *blocks = rdx_tap_blocks_create(&format);
    assert(blocks);
    static received got;
    memset(&got, 0, sizeof(got));
    static float left[480], right[480];
    for (size_t frame = 0; frame < 480; frame++) {
        left[frame] = 0.25f;
        right[frame] = -0.5f;
    }
    for (uint32_t chunk = 0; chunk < 2; chunk++) {
        two_buffers buffers = planar(left, right, 480);
        assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(3.0 + chunk * 0.01),
            chunk * 480.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    }
    assert(got.count == 2);
    assert(got.timestamps[0] == micros(3.0) && got.timestamps[1] == micros(3.01));
    for (size_t frame = 0; frame < 480; frame++) {
        assert(abs(got.samples[1][frame * 2] - 8192) <= 2);
        assert(abs(got.samples[1][frame * 2 + 1] + 16384) <= 2);
    }
    rdx_tap_blocks_destroy(blocks);
}

/* A 44.1 kHz device is resampled to 48 kHz: blocks come every 10 ms of the input's time, the
   first stamped with the first input sample's time, a step in the input shows at its own time
   in the stamps, and a 1 kHz tone stays a 1 kHz tone. */
static void another_rate_is_resampled_on_the_same_clock(void) {
    AudioStreamBasicDescription format = float_format(44100, 0, 2);
    rdx_tap_blocks *blocks = rdx_tap_blocks_create(&format);
    assert(blocks);
    static received got;
    memset(&got, 0, sizeof(got));
    static float samples[441 * 2];
    const double start = 11.0;
    for (uint32_t chunk = 0; chunk < 100; chunk++) {
        for (uint32_t frame = 0; frame < 441; frame++) {
            uint32_t at = chunk * 441 + frame;
            samples[frame * 2] = at < 22050 ? 0.0f : 0.5f;
            samples[frame * 2 + 1] = (float)(0.5 * sin(2.0 * M_PI * 1000.0 * at / 44100.0));
        }
        two_buffers buffers = interleaved(samples, 441);
        assert(rdx_tap_blocks_push(blocks, &buffers.list, 441, micros(start + chunk * 0.01),
            chunk * 441.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    }
    assert(got.count >= 98 && got.count <= 100);
    assert(llabs(got.timestamps[0] - micros(start)) <= 1);
    for (size_t index = 1; index < got.count; index++)
        assert(llabs(got.timestamps[index] - got.timestamps[index - 1] - 10000) <= 1);
    double step = -1;
    for (size_t index = 0; index < got.count && step < 0; index++)
        for (size_t frame = 0; frame < 480; frame++)
            if (got.samples[index][frame * 2] > 8192) {
                step = got.timestamps[index] + frame * 1e6 / 48000.0;
                break;
            }
    assert(fabs(step - (start + 0.5) * 1e6) <= 500.0);
    int crossings = 0;
    for (size_t index = 10; index < 90; index++)
        for (size_t frame = 0; frame < 480; frame++) {
            int16_t now = got.samples[index][frame * 2 + 1];
            int16_t before = frame ? got.samples[index][(frame - 1) * 2 + 1] :
                got.samples[index - 1][479 * 2 + 1];
            if ((before < 0) != (now < 0)) crossings++;
        }
    assert(abs(crossings - 1600) <= 4);
    rdx_tap_blocks_destroy(blocks);
}

/* An IO buffer that does not follow the one before by its sample time starts the blocks over:
   the part block is dropped, and the next block starts at the new buffer's time. */
static void a_break_in_sample_time_starts_the_blocks_over(void) {
    AudioStreamBasicDescription format = float_format(48000, 0, 2);
    rdx_tap_blocks *blocks = rdx_tap_blocks_create(&format);
    assert(blocks);
    static received got;
    memset(&got, 0, sizeof(got));
    static float samples[480 * 2];
    two_buffers buffers = interleaved(samples, 300);
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 300, micros(5.0), 0.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    assert(got.count == 0);
    buffers = interleaved(samples, 480);
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(6.0), 10000.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    assert(got.count == 1 && got.timestamps[0] == micros(6.0));
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(6.01), 10480.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    assert(got.count == 2 && got.timestamps[1] == micros(6.01));
    /* A restart drops the part block too. */
    buffers = interleaved(samples, 200);
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 200, micros(6.02), 10960.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    rdx_tap_blocks_restart(blocks);
    buffers = interleaved(samples, 480);
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(6.0242), 11160.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    assert(got.count == 3 && got.timestamps[2] == micros(6.0242));
    /* A new run stamped no later than the last block hands on nothing that would go back. */
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(6.0), 50000.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    assert(got.count == 3);
    rdx_tap_blocks_destroy(blocks);
}

/* The device's rate changes under the tap: the blocks take the new format, make their converter
   again and start a new run even where the sample time goes on, and the stamps go on rising,
   10 ms apart on the new buffers' host times. A format they cannot take leaves the old one. */
static void a_new_rate_rebuilds_the_converter_and_the_stamps_go_on(void) {
    AudioStreamBasicDescription format = float_format(48000, 0, 2);
    rdx_tap_blocks *blocks = rdx_tap_blocks_create(&format);
    assert(blocks);
    static received got;
    memset(&got, 0, sizeof(got));
    static float samples[480 * 2];
    for (uint32_t chunk = 0; chunk < 3; chunk++) {
        two_buffers buffers = interleaved(samples, 480);
        assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(20.0 + chunk * 0.01), chunk * 480.0,
            sink, &got) == RDX_TAP_BLOCKS_OK);
    }
    assert(got.count == 3);
    AudioStreamBasicDescription slower = float_format(44100, 0, 2);
    assert(rdx_tap_blocks_set_format(blocks, &slower) == RDX_TAP_BLOCKS_OK);
    AudioStreamBasicDescription mono = float_format(48000, 0, 1);
    assert(rdx_tap_blocks_set_format(blocks, &mono) == RDX_TAP_BLOCKS_INVALID);
    assert(rdx_tap_blocks_set_format(blocks, NULL) == RDX_TAP_BLOCKS_INVALID);
    assert(rdx_tap_blocks_set_format(NULL, &slower) == RDX_TAP_BLOCKS_INVALID);
    static float slow[441 * 2];
    for (uint32_t chunk = 0; chunk < 50; chunk++) {
        two_buffers buffers = interleaved(slow, 441);
        assert(rdx_tap_blocks_push(blocks, &buffers.list, 441, micros(20.03 + chunk * 0.01),
            1440.0 + chunk * 441.0, sink, &got) == RDX_TAP_BLOCKS_OK);
    }
    assert(got.count >= 3 + 48 && got.count <= 3 + 50);
    assert(llabs(got.timestamps[3] - micros(20.03)) <= 1);
    for (size_t index = 4; index < got.count; index++)
        assert(llabs(got.timestamps[index] - got.timestamps[index - 1] - 10000) <= 1);
    rdx_tap_blocks_destroy(blocks);
}

/* Buffers that do not hold what they say, or carry no host time, are refused and hand on
   nothing; a format other than two channels of linear PCM gets no converter. */
static void malformed_input_is_refused(void) {
    AudioStreamBasicDescription format = float_format(48000, 0, 2);
    rdx_tap_blocks *blocks = rdx_tap_blocks_create(&format);
    assert(blocks);
    static received got;
    memset(&got, 0, sizeof(got));
    static float samples[480 * 2];
    two_buffers buffers = interleaved(samples, 480);
    buffers.list.mBuffers[0].mDataByteSize -= 4;
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(1.0), 0.0, sink, &got) == RDX_TAP_BLOCKS_INVALID);
    buffers = interleaved(samples, 480);
    buffers.list.mBuffers[0].mData = NULL;
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(1.0), 0.0, sink, &got) == RDX_TAP_BLOCKS_INVALID);
    two_buffers two = planar(samples, samples, 480);
    assert(rdx_tap_blocks_push(blocks, &two.list, 480, micros(1.0), 0.0, sink, &got) == RDX_TAP_BLOCKS_INVALID);
    buffers = interleaved(samples, 480);
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, 0, 0.0, sink, &got) == RDX_TAP_BLOCKS_INVALID);
    assert(rdx_tap_blocks_push(blocks, &buffers.list, 480, micros(1.0), NAN, sink, &got) == RDX_TAP_BLOCKS_INVALID);
    assert(rdx_tap_blocks_push(blocks, NULL, 480, micros(1.0), 0.0, sink, &got) == RDX_TAP_BLOCKS_INVALID);
    assert(got.count == 0);
    rdx_tap_blocks_destroy(blocks);

    AudioStreamBasicDescription mono = float_format(48000, 0, 1);
    assert(!rdx_tap_blocks_create(&mono));
    AudioStreamBasicDescription coded = float_format(48000, 0, 2);
    coded.mFormatID = kAudioFormatMPEG4AAC;
    assert(!rdx_tap_blocks_create(&coded));
    AudioStreamBasicDescription rateless = float_format(0, 0, 2);
    assert(!rdx_tap_blocks_create(&rateless));
    assert(!rdx_tap_blocks_create(NULL));
}

int main(void) {
    blocks_follow_the_io_buffers_host_times();
    planar_input_keeps_its_channels();
    another_rate_is_resampled_on_the_same_clock();
    a_break_in_sample_time_starts_the_blocks_over();
    a_new_rate_rebuilds_the_converter_and_the_stamps_go_on();
    malformed_input_is_refused();
    printf("tap blocks checks passed\n");
    return 0;
}
