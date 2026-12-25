/*
 * Portable unit tests for the RDX Windows virtual microphone frozen IOCTL ABI
 * (public_ioctl.h) and kernel PCM ring buffer (ringbuf.c).
 *
 * Build & run on macOS/Linux:
 *   clang -std=c11 -Wall -Wextra -Werror -Wpedantic \
 *     -I native/windows/virtmic \
 *     native/windows/virtmic/ringbuf.c \
 *     native/windows/virtmic/tests/test_ringbuf.c \
 *     -o /tmp/test_virtmic_ringbuf && /tmp/test_virtmic_ringbuf
 */

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "public_ioctl.h"
#include "ringbuf.h"

static int g_failures = 0;

#define EXPECT_TRUE(cond)                                                        \
    do {                                                                         \
        if (!(cond)) {                                                           \
            fprintf(stderr, "FAIL %s:%d: expected true: %s\n",                   \
                    __FILE__, __LINE__, #cond);                                  \
            g_failures++;                                                        \
        }                                                                        \
    } while (0)

#define EXPECT_EQ_U64(actual, expected)                                          \
    do {                                                                         \
        uint64_t _a = (uint64_t)(actual);                                        \
        uint64_t _e = (uint64_t)(expected);                                      \
        if (_a != _e) {                                                          \
            fprintf(stderr, "FAIL %s:%d: %s == %llu, expected %llu\n",           \
                    __FILE__, __LINE__, #actual,                                 \
                    (unsigned long long)_a, (unsigned long long)_e);             \
            g_failures++;                                                        \
        }                                                                        \
    } while (0)

#define EXPECT_EQ_I32(actual, expected)                                          \
    do {                                                                         \
        int32_t _a = (int32_t)(actual);                                          \
        int32_t _e = (int32_t)(expected);                                        \
        if (_a != _e) {                                                          \
            fprintf(stderr, "FAIL %s:%d: %s == %d, expected %d\n",               \
                    __FILE__, __LINE__, #actual, (int)_a, (int)_e);              \
            g_failures++;                                                        \
        }                                                                        \
    } while (0)

static uint32_t float_to_bits(float v) {
    uint32_t bits = 0;
    memcpy(&bits, &v, sizeof(bits));
    return bits;
}

static void test_abi_layout_and_constants(void) {
    GUID guid = RDX_VIRTMIC_CONTROL_GUID_INITIALIZER;

    EXPECT_EQ_U64(RDX_VIRTMIC_ABI_VERSION, 1u);
    EXPECT_EQ_U64(RDX_VIRTMIC_SAMPLE_RATE, 48000u);
    EXPECT_EQ_U64(RDX_VIRTMIC_CHANNELS, 1u);
    EXPECT_EQ_U64(RDX_VIRTMIC_MAX_WRITE_FRAMES, 1920u);
    EXPECT_EQ_U64(RDX_VIRTMIC_FADE_FRAMES, 240u);

    /* Exact CTL_CODE values so Wave 2 Rust FFI can pin them verbatim. */
    EXPECT_EQ_U64(IOCTL_RDX_VIRTMIC_GET_INFO, 0x001D6000u);
    EXPECT_EQ_U64(IOCTL_RDX_VIRTMIC_SET_STATE, 0x001DA004u);
    EXPECT_EQ_U64(IOCTL_RDX_VIRTMIC_WRITE_PCM, 0x001DA008u);

    /* Control interface GUID {21A9F9FF-79DC-4815-A6FA-AA8B26437207} (all 16 bytes). */
    EXPECT_EQ_U64(guid.Data1, 0x21a9f9ffu);
    EXPECT_EQ_U64(guid.Data2, 0x79dcu);
    EXPECT_EQ_U64(guid.Data3, 0x4815u);
    EXPECT_EQ_U64(guid.Data4[0], 0xa6u);
    EXPECT_EQ_U64(guid.Data4[1], 0xfau);
    EXPECT_EQ_U64(guid.Data4[2], 0xaau);
    EXPECT_EQ_U64(guid.Data4[3], 0x8bu);
    EXPECT_EQ_U64(guid.Data4[4], 0x26u);
    EXPECT_EQ_U64(guid.Data4[5], 0x43u);
    EXPECT_EQ_U64(guid.Data4[6], 0x72u);
    EXPECT_EQ_U64(guid.Data4[7], 0x07u);

    /* Exact struct sizes and zero-padding member offsets. */
    EXPECT_EQ_U64(sizeof(RDX_VIRTMIC_INFO), 32u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, abi_version), 0u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, driver_version), 4u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, sample_rate), 8u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, channels), 12u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, bits_per_sample), 16u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, active_readers), 20u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, jack_connected), 24u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_INFO, armed), 28u);

    EXPECT_EQ_U64(sizeof(RDX_VIRTMIC_STATE), 16u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_STATE, armed), 0u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_STATE, jack_connected), 4u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_STATE, sample_rate), 8u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_STATE, flags), 12u);

    EXPECT_EQ_U64(sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER), 16u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_HEADER, format), 0u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_HEADER, frame_count), 4u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_HEADER, flags), 8u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_HEADER, sequence), 12u);

    EXPECT_EQ_U64(sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT), 32u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_RESULT, ring_fill_frames), 0u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_RESULT, ring_capacity_frames), 4u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_RESULT, wavert_position_frames), 8u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_RESULT, underruns), 16u);
    EXPECT_EQ_U64(offsetof(RDX_VIRTMIC_WRITE_PCM_RESULT, overruns), 24u);
}

static void test_wrap_around_fifo_and_telemetry(void) {
    RDX_PCM_RINGBUF rb;
    RDX_VIRTMIC_WRITE_PCM_RESULT tel;
    int16_t in[40];
    int16_t out[40];

    rdx_ringbuf_init(&rb, 64u, RDX_VIRTMIC_FADE_FRAMES);
    rdx_ringbuf_arm(&rb);

    /* Exercise 5 write/read cycles of 40 frames across a 64-frame ring (wraps repeatedly). */
    for (uint32_t round = 0; round < 5u; ++round) {
        for (uint32_t i = 0; i < 40u; ++i) {
            in[i] = (int16_t)(round * 100u + i + 1u);
        }
        EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 40u), 40u);
        EXPECT_EQ_U64(rb.fill, 40u);

        memset(out, 0x55, sizeof(out));
        rdx_ringbuf_read_mono_s16(&rb, out, 40u);
        for (uint32_t i = 0; i < 40u; ++i) {
            EXPECT_EQ_I32(out[i], in[i]);
        }
        EXPECT_EQ_U64(rb.fill, 0u);
    }

    /* Partial overlap write (50) -> read (20) -> write (34) -> read (64) across wrap boundary. */
    int16_t a[50];
    int16_t b[34];
    int16_t c[64];
    for (uint32_t i = 0; i < 50u; ++i) a[i] = (int16_t)(1000 + (int32_t)i);
    for (uint32_t i = 0; i < 34u; ++i) b[i] = (int16_t)(2000 + (int32_t)i);

    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, a, 50u), 50u);
    rdx_ringbuf_read_mono_s16(&rb, out, 20u);
    for (uint32_t i = 0; i < 20u; ++i) EXPECT_EQ_I32(out[i], a[i]);

    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, b, 34u), 34u);
    EXPECT_EQ_U64(rb.fill, 64u);

    rdx_ringbuf_read_mono_s16(&rb, c, 64u);
    for (uint32_t i = 0; i < 30u; ++i) EXPECT_EQ_I32(c[i], a[20u + i]);
    for (uint32_t i = 0; i < 34u; ++i) EXPECT_EQ_I32(c[30u + i], b[i]);

    rdx_ringbuf_snapshot_telemetry(&rb, &tel);
    EXPECT_EQ_U64(tel.ring_fill_frames, 0u);
    EXPECT_EQ_U64(tel.ring_capacity_frames, 64u);
    EXPECT_EQ_U64(tel.wavert_position_frames, 5u * 40u + 20u + 64u);
    EXPECT_EQ_U64(tel.underruns, 0u);
    EXPECT_EQ_U64(tel.overruns, 0u);
}

static void test_disarm_fade_to_zero_and_scrub(void) {
    RDX_PCM_RINGBUF rb;
    int16_t loud[480];
    int16_t out[320];

    rdx_ringbuf_init(&rb, RDX_VIRTMIC_RING_CAPACITY_FRAMES, RDX_VIRTMIC_FADE_FRAMES);
    rdx_ringbuf_arm(&rb);

    for (uint32_t i = 0; i < 480u; ++i) loud[i] = 24000;
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, loud, 480u), 480u);

    /* Consume 160 frames so last_sample == 24000 while 320 frames remain queued. */
    rdx_ringbuf_read_mono_s16(&rb, out, 160u);
    EXPECT_EQ_I32(out[159], 24000);
    EXPECT_EQ_U64(rb.fill, 320u);

    /* Disarm: must scrub queued audio to zero and arm a 240-sample (5 ms) linear ramp. */
    rdx_ringbuf_disarm(&rb);
    EXPECT_EQ_U64(rb.armed, 0u);
    EXPECT_EQ_U64(rb.fill, 0u);
    for (uint32_t i = 0; i < RDX_VIRTMIC_RING_CAPACITY_FRAMES; ++i) {
        if (rb.samples[i] != 0) {
            fprintf(stderr, "FAIL: rb.samples[%u] == %d not scrubbed on disarm\n",
                    i, (int)rb.samples[i]);
            g_failures++;
            break;
        }
    }

    /* Writes while disarmed are rejected safely without leaking into the buffer. */
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, loud, 480u), 0u);
    EXPECT_EQ_U64(rb.fill, 0u);

    /* Read 320 frames: first 240 ramp linearly from 24000 -> 0; remaining 80 are hard zero. */
    rdx_ringbuf_read_mono_s16(&rb, out, 320u);
    EXPECT_EQ_I32(out[0], 23900);   /* 24000 * 239 / 240 */
    EXPECT_EQ_I32(out[120], 11900); /* 24000 * 119 / 240 */
    EXPECT_EQ_I32(out[239], 0);     /* 24000 * 0 / 240 */
    for (uint32_t i = 1; i < 240u; ++i) {
        EXPECT_TRUE(out[i] <= out[i - 1]);
        EXPECT_TRUE(out[i] >= 0);
    }
    for (uint32_t i = 240u; i < 320u; ++i) {
        EXPECT_EQ_I32(out[i], 0);
    }
    /* Disarmed silence must not inflate underrun telemetry. */
    EXPECT_EQ_U64(rb.underruns, 0u);
}

static void test_underrun_fade_zero_fill_and_recovery(void) {
    RDX_PCM_RINGBUF rb;
    int16_t in[100];
    int16_t out[400];

    rdx_ringbuf_init(&rb, RDX_VIRTMIC_RING_CAPACITY_FRAMES, RDX_VIRTMIC_FADE_FRAMES);
    rdx_ringbuf_arm(&rb);

    for (uint32_t i = 0; i < 100u; ++i) in[i] = -16000;
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 100u), 100u);

    /* Request 400 frames when only 100 are buffered: 100 real + 240 fade + 60 zeros. */
    rdx_ringbuf_read_mono_s16(&rb, out, 400u);
    EXPECT_EQ_U64(rb.underruns, 1u);
    for (uint32_t i = 0; i < 100u; ++i) EXPECT_EQ_I32(out[i], -16000);

    /* Negative amplitude ramps monotonically up toward 0 over 240 frames. */
    EXPECT_EQ_I32(out[100], (int32_t)((-16000 * 239) / 240));
    EXPECT_EQ_I32(out[339], 0);
    for (uint32_t i = 101u; i < 340u; ++i) {
        EXPECT_TRUE(out[i] >= out[i - 1]);
        EXPECT_TRUE(out[i] <= 0);
    }
    for (uint32_t i = 340u; i < 400u; ++i) {
        EXPECT_EQ_I32(out[i], 0);
    }

    /* Mid-fade recovery: write 40 frames, read 100 (starts fade), then write 50 and read 50. */
    for (uint32_t i = 0; i < 40u; ++i) in[i] = 12000;
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 40u), 40u);
    rdx_ringbuf_read_mono_s16(&rb, out, 100u);
    EXPECT_EQ_U64(rb.underruns, 2u);
    EXPECT_TRUE(rb.fade_remaining == 180u); /* 240 - 60 fade frames consumed */

    for (uint32_t i = 0; i < 50u; ++i) in[i] = 7777;
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 50u), 50u);
    rdx_ringbuf_read_mono_s16(&rb, out, 50u);
    EXPECT_EQ_U64(rb.underruns, 2u);
    EXPECT_EQ_U64(rb.fade_remaining, 0u);
    for (uint32_t i = 0; i < 50u; ++i) EXPECT_EQ_I32(out[i], 7777);
}

static void test_overrun_drops_oldest_and_accounts_all_frames(void) {
    RDX_PCM_RINGBUF rb;
    int16_t batch1[60];
    int16_t batch2[50];
    int16_t huge[200];
    int16_t out[64];

    rdx_ringbuf_init(&rb, 64u, RDX_VIRTMIC_FADE_FRAMES);
    rdx_ringbuf_arm(&rb);

    for (uint32_t i = 0; i < 60u; ++i) batch1[i] = (int16_t)(100 + (int32_t)i);
    for (uint32_t i = 0; i < 50u; ++i) batch2[i] = (int16_t)(500 + (int32_t)i);

    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, batch1, 60u), 60u);
    /* Writing 50 frames when only 4 slots are free must drop 46 oldest frames. */
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, batch2, 50u), 50u);
    EXPECT_EQ_U64(rb.fill, 64u);
    EXPECT_EQ_U64(rb.overruns, 46u);

    rdx_ringbuf_read_mono_s16(&rb, out, 64u);
    for (uint32_t i = 0; i < 14u; ++i) EXPECT_EQ_I32(out[i], batch1[46u + i]);
    for (uint32_t i = 0; i < 50u; ++i) EXPECT_EQ_I32(out[14u + i], batch2[i]);

    /* Writing more than ring capacity drops existing fill + excess leading input frames. */
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, batch1, 10u), 10u);
    for (uint32_t i = 0; i < 200u; ++i) huge[i] = (int16_t)(1000 + (int32_t)i);
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, huge, 200u), 64u);
    EXPECT_EQ_U64(rb.fill, 64u);
    /* Prior 46 + (10 queued + 200 incoming - 64 retained = 146) = 192. */
    EXPECT_EQ_U64(rb.overruns, 192u);

    rdx_ringbuf_read_mono_s16(&rb, out, 64u);
    for (uint32_t i = 0; i < 64u; ++i) EXPECT_EQ_I32(out[i], huge[136u + i]);
}

static void test_hard_reset_immediate_zero(void) {
    RDX_PCM_RINGBUF rb;
    int16_t in[200];
    int16_t out[64];

    rdx_ringbuf_init(&rb, 256u, RDX_VIRTMIC_FADE_FRAMES);
    rdx_ringbuf_arm(&rb);
    for (uint32_t i = 0; i < 200u; ++i) in[i] = 30000;
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 200u), 200u);
    rdx_ringbuf_read_mono_s16(&rb, out, 32u);
    EXPECT_EQ_I32(out[31], 30000);

    /* Simulate EvtFileCleanup / TerminateProcess: hard immediate zero with no tail. */
    rdx_ringbuf_hard_reset(&rb);
    EXPECT_EQ_U64(rb.armed, 0u);
    EXPECT_EQ_U64(rb.fill, 0u);
    EXPECT_EQ_U64(rb.fade_remaining, 0u);
    EXPECT_EQ_I32(rb.last_sample, 0);
    for (uint32_t i = 0; i < 256u; ++i) {
        if (rb.samples[i] != 0) {
            fprintf(stderr, "FAIL: rb.samples[%u] == %d after hard reset\n",
                    i, (int)rb.samples[i]);
            g_failures++;
            break;
        }
    }

    memset(out, 0x7f, sizeof(out));
    rdx_ringbuf_read_mono_s16(&rb, out, 64u);
    for (uint32_t i = 0; i < 64u; ++i) {
        EXPECT_EQ_I32(out[i], 0);
    }
}

static void test_flush_scrubs_and_fades_while_staying_armed(void) {
    RDX_PCM_RINGBUF rb;
    int16_t in[300];
    int16_t out[300];

    rdx_ringbuf_init(&rb, 512u, RDX_VIRTMIC_FADE_FRAMES);
    rdx_ringbuf_arm(&rb);

    for (uint32_t i = 0; i < 300u; ++i) in[i] = 20000;
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 300u), 300u);
    rdx_ringbuf_read_mono_s16(&rb, out, 100u);
    EXPECT_EQ_I32(out[99], 20000);
    EXPECT_EQ_U64(rb.fill, 200u);

    /* Flush must scrub queued samples, preserve armed=1, and arm a 240-sample fade. */
    rdx_ringbuf_flush(&rb);
    EXPECT_EQ_U64(rb.armed, 1u);
    EXPECT_EQ_U64(rb.fill, 0u);
    EXPECT_EQ_U64(rb.fade_remaining, RDX_VIRTMIC_FADE_FRAMES);
    for (uint32_t i = 0; i < 512u; ++i) {
        if (rb.samples[i] != 0) {
            fprintf(stderr, "FAIL: rb.samples[%u] == %d not scrubbed on flush\n",
                    i, (int)rb.samples[i]);
            g_failures++;
            break;
        }
    }

    /* Reading immediately after flush ramps linearly toward 0 over 240 frames, then zeros. */
    rdx_ringbuf_read_mono_s16(&rb, out, 300u);
    EXPECT_EQ_I32(out[0], (int32_t)((20000 * 239) / 240));
    EXPECT_EQ_I32(out[239], 0);
    for (uint32_t i = 1u; i < 240u; ++i) {
        EXPECT_TRUE(out[i] <= out[i - 1u]);
        EXPECT_TRUE(out[i] >= 0);
    }
    for (uint32_t i = 240u; i < 300u; ++i) {
        EXPECT_EQ_I32(out[i], 0);
    }

    /* Because flush keeps armed == 1, fresh writes succeed immediately without re-arming. */
    for (uint32_t i = 0; i < 32u; ++i) in[i] = (int16_t)(4000 + (int32_t)i);
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 32u), 32u);
    rdx_ringbuf_read_mono_s16(&rb, out, 32u);
    for (uint32_t i = 0; i < 32u; ++i) {
        EXPECT_EQ_I32(out[i], in[i]);
    }

    /* Flush with fade_total == 0 immediately clears last_sample with no fade tail. */
    rdx_ringbuf_init(&rb, 64u, 0u);
    rdx_ringbuf_arm(&rb);
    EXPECT_EQ_U64(rdx_ringbuf_write_s16(&rb, in, 16u), 16u);
    rdx_ringbuf_read_mono_s16(&rb, out, 8u);
    rdx_ringbuf_flush(&rb);
    EXPECT_EQ_U64(rb.armed, 1u);
    EXPECT_EQ_U64(rb.fill, 0u);
    EXPECT_EQ_U64(rb.fade_remaining, 0u);
    EXPECT_EQ_I32(rb.last_sample, 0);

    /* Flush while disarmed must leave armed == 0. */
    rdx_ringbuf_disarm(&rb);
    rdx_ringbuf_flush(&rb);
    EXPECT_EQ_U64(rb.armed, 0u);
}

static void test_f32_write_disarmed_wrap_and_overruns(void) {
    RDX_PCM_RINGBUF rb;
    uint32_t f32_a[12];
    int16_t exp_a[12];
    uint32_t f32_b[12];
    int16_t exp_b[12];
    uint32_t f32_huge[24];
    int16_t exp_huge[24];
    int16_t out[16];

    rdx_ringbuf_init(&rb, 16u, RDX_VIRTMIC_FADE_FRAMES);

    for (uint32_t i = 0; i < 12u; ++i) {
        int32_t num = (int32_t)i - 6;
        f32_a[i] = float_to_bits((float)num / 16.0f);
        exp_a[i] = (int16_t)(num * 2048);
    }

    /* Disarmed F32 writes fail closed without mutating fill or overrun counters. */
    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_a, 12u), 0u);
    EXPECT_EQ_U64(rb.fill, 0u);
    EXPECT_EQ_U64(rb.overruns, 0u);

    rdx_ringbuf_arm(&rb);

    /* Wrap-around FIFO: write 10 -> read 6 -> write 12 (wraps past slot 15 -> 0..5) -> read 16. */
    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_a, 10u), 10u);
    rdx_ringbuf_read_mono_s16(&rb, out, 6u);
    for (uint32_t i = 0; i < 6u; ++i) {
        EXPECT_EQ_I32(out[i], exp_a[i]);
    }

    f32_b[0] = 0x7FC00000u; exp_b[0] = 0;       /* qNaN -> 0 */
    f32_b[1] = 0x7F800000u; exp_b[1] = 32767;   /* +Inf -> 32767 */
    f32_b[2] = 0xFF800000u; exp_b[2] = -32768;  /* -Inf -> -32768 */
    f32_b[3] = float_to_bits(-0.5f);  exp_b[3] = -16384;
    f32_b[4] = float_to_bits(0.25f);  exp_b[4] = 8192;
    for (uint32_t i = 5u; i < 12u; ++i) {
        f32_b[i] = float_to_bits((float)i / 32.0f);
        exp_b[i] = (int16_t)(i * 1024u);
    }

    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_b, 12u), 12u);
    EXPECT_EQ_U64(rb.fill, 16u);
    EXPECT_EQ_U64(rb.overruns, 0u);

    rdx_ringbuf_read_mono_s16(&rb, out, 16u);
    for (uint32_t i = 0; i < 4u; ++i) {
        EXPECT_EQ_I32(out[i], exp_a[6u + i]);
    }
    for (uint32_t i = 0; i < 12u; ++i) {
        EXPECT_EQ_I32(out[4u + i], exp_b[i]);
    }

    /* Partial overrun: 12 queued + 10 incoming in 16-frame ring drops 6 oldest. */
    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_a, 12u), 12u);
    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_b, 10u), 10u);
    EXPECT_EQ_U64(rb.fill, 16u);
    EXPECT_EQ_U64(rb.overruns, 6u);

    rdx_ringbuf_read_mono_s16(&rb, out, 16u);
    for (uint32_t i = 0; i < 6u; ++i) {
        EXPECT_EQ_I32(out[i], exp_a[6u + i]);
    }
    for (uint32_t i = 0; i < 10u; ++i) {
        EXPECT_EQ_I32(out[6u + i], exp_b[i]);
    }

    /* Oversized write (> capacity): 4 queued + 24 incoming retains final 16, drops 12. */
    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_a, 4u), 4u);
    for (uint32_t i = 0; i < 24u; ++i) {
        int32_t num = (int32_t)i - 12;
        f32_huge[i] = float_to_bits((float)num / 32.0f);
        exp_huge[i] = (int16_t)(num * 1024);
    }
    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_huge, 24u), 16u);
    EXPECT_EQ_U64(rb.fill, 16u);
    EXPECT_EQ_U64(rb.overruns, 18u); /* prior 6 + (4 queued + 8 excess leading) */

    rdx_ringbuf_read_mono_s16(&rb, out, 16u);
    for (uint32_t i = 0; i < 16u; ++i) {
        EXPECT_EQ_I32(out[i], exp_huge[8u + i]);
    }
}

static void test_integer_pcm_conversions_and_capture_render(void) {
    /* Exhaustive bit-exact verification of int16 -> IEEE-754 float32 across all 65,536 values. */
    for (int32_t v = -32768; v <= 32767; ++v) {
        int16_t s = (int16_t)v;
        uint32_t actual = rdx_pcm_s16_to_f32_bits(s);
        float expected_f = (float)s / 32768.0f;
        uint32_t expected = float_to_bits(expected_f);
        if (actual != expected) {
            fprintf(stderr, "FAIL s16_to_f32(%d): got 0x%08x, expected 0x%08x\n",
                    (int)s, actual, expected);
            g_failures++;
            break;
        }
    }

    /* IEEE-754 float32 -> int16 clamping, NaN/Inf/subnormal safety (zero-trust user input). */
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(float_to_bits(0.0f)), 0);
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(0x80000000u), 0); /* -0.0f */
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(float_to_bits(0.5f)), 16384);
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(float_to_bits(-0.5f)), -16384);
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(float_to_bits(1.0f)), 32767);
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(float_to_bits(-1.0f)), -32768);
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(float_to_bits(2.5f)), 32767);
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(float_to_bits(-2.5f)), -32768);
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(0x7F800000u), 32767);  /* +Inf -> clamp */
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(0xFF800000u), -32768); /* -Inf -> clamp */
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(0x7FC00000u), 0);      /* qNaN -> 0 */
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(0x7F800001u), 0);      /* sNaN -> 0 */
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(0x00000001u), 0);      /* +subnormal -> 0 */
    EXPECT_EQ_I32(rdx_pcm_f32_bits_to_s16(0x80000001u), 0);      /* -subnormal -> 0 */

    /* Float32 write path into ring buffer. */
    RDX_PCM_RINGBUF rb;
    rdx_ringbuf_init(&rb, 64u, RDX_VIRTMIC_FADE_FRAMES);
    rdx_ringbuf_arm(&rb);
    uint32_t f32_in[4] = {
        float_to_bits(0.5f),
        float_to_bits(-0.5f),
        float_to_bits(1.0f),
        float_to_bits(-1.0f),
    };
    int16_t mono_out[4] = {0};
    EXPECT_EQ_U64(rdx_ringbuf_write_f32_bits(&rb, f32_in, 4u), 4u);
    rdx_ringbuf_read_mono_s16(&rb, mono_out, 4u);
    EXPECT_EQ_I32(mono_out[0], 16384);
    EXPECT_EQ_I32(mono_out[1], -16384);
    EXPECT_EQ_I32(mono_out[2], 32767);
    EXPECT_EQ_I32(mono_out[3], -32768);

    /* Volume dB (Q16) -> linear Q15 attenuation + monotonic curve. */
    EXPECT_EQ_U64(rdx_pcm_db_q16_to_linear_q15(0), 32768u);
    EXPECT_EQ_U64(rdx_pcm_db_q16_to_linear_q15(6 * 65536), 32768u);
    EXPECT_EQ_U64(rdx_pcm_db_q16_to_linear_q15(-96 * 65536), 0u);
    uint32_t g6 = rdx_pcm_db_q16_to_linear_q15(-6 * 65536);
    uint32_t g12 = rdx_pcm_db_q16_to_linear_q15(-12 * 65536);
    EXPECT_TRUE(g6 >= 16200u && g6 <= 16600u);  /* -6 dB ~= 0.5012 * 32768 = 16423 */
    EXPECT_TRUE(g12 >= 8100u && g12 <= 8350u);  /* -12 dB ~= 0.2512 * 32768 = 8231 */
    EXPECT_TRUE(g6 > g12);

    /* Dual-mono stereo float32 capture render with gain and mute. */
    int16_t src[2] = { 16384, -32768 };
    uint32_t stereo_f32[4] = { 0xdeadbeefu, 0xdeadbeefu, 0xdeadbeefu, 0xdeadbeefu };
    rdx_pcm_render_capture(src, 2u, stereo_f32, 2u, 1u, 16384u /* 0.5 gain */, 0u);
    EXPECT_EQ_U64(stereo_f32[0], float_to_bits(0.25f));
    EXPECT_EQ_U64(stereo_f32[1], float_to_bits(0.25f));
    EXPECT_EQ_U64(stereo_f32[2], float_to_bits(-0.5f));
    EXPECT_EQ_U64(stereo_f32[3], float_to_bits(-0.5f));

    /* Muted render emits exact zeros regardless of input or gain. */
    rdx_pcm_render_capture(src, 2u, stereo_f32, 2u, 1u, 32768u, 1u);
    for (uint32_t i = 0; i < 4u; ++i) {
        EXPECT_EQ_U64(stereo_f32[i], 0u);
    }

    /* Mono float32 capture render (unity and quarter gain). */
    uint32_t mono_f32[2] = { 0xdeadbeefu, 0xdeadbeefu };
    rdx_pcm_render_capture(src, 2u, mono_f32, 1u, 1u, 32768u, 0u);
    EXPECT_EQ_U64(mono_f32[0], float_to_bits(0.5f));
    EXPECT_EQ_U64(mono_f32[1], float_to_bits(-1.0f));

    rdx_pcm_render_capture(src, 2u, mono_f32, 1u, 1u, 8192u /* 0.25 gain */, 0u);
    EXPECT_EQ_U64(mono_f32[0], float_to_bits(0.125f));
    EXPECT_EQ_U64(mono_f32[1], float_to_bits(-0.25f));

    /* Mono S16 capture render (unity and half gain). */
    int16_t src_s16[3] = { 32767, -32768, -16384 };
    int16_t mono_s16[3] = { 0x5555, 0x5555, 0x5555 };
    rdx_pcm_render_capture(src_s16, 3u, mono_s16, 1u, 0u, 32768u, 0u);
    EXPECT_EQ_I32(mono_s16[0], 32767);
    EXPECT_EQ_I32(mono_s16[1], -32768);
    EXPECT_EQ_I32(mono_s16[2], -16384);

    rdx_pcm_render_capture(src_s16, 3u, mono_s16, 1u, 0u, 16384u, 0u);
    EXPECT_EQ_I32(mono_s16[0], 16383);
    EXPECT_EQ_I32(mono_s16[1], -16384);
    EXPECT_EQ_I32(mono_s16[2], -8192);

    /* Dual-mono stereo S16 capture render with attenuation. */
    int16_t stereo_s16[6];
    memset(stereo_s16, 0x55, sizeof(stereo_s16));
    rdx_pcm_render_capture(src_s16, 3u, stereo_s16, 2u, 0u, 16384u, 0u);
    EXPECT_EQ_I32(stereo_s16[0], 16383);
    EXPECT_EQ_I32(stereo_s16[1], 16383);
    EXPECT_EQ_I32(stereo_s16[2], -16384);
    EXPECT_EQ_I32(stereo_s16[3], -16384);
    EXPECT_EQ_I32(stereo_s16[4], -8192);
    EXPECT_EQ_I32(stereo_s16[5], -8192);

    /* Zero-gain, muted S16, and NULL input guards emit exact zeros (no stale buffer leak). */
    memset(stereo_s16, 0x55, sizeof(stereo_s16));
    rdx_pcm_render_capture(src_s16, 3u, stereo_s16, 2u, 0u, 0u, 0u);
    for (uint32_t i = 0; i < 6u; ++i) EXPECT_EQ_I32(stereo_s16[i], 0);

    memset(mono_s16, 0x55, sizeof(mono_s16));
    rdx_pcm_render_capture(src_s16, 3u, mono_s16, 1u, 0u, 32768u, 1u);
    for (uint32_t i = 0; i < 3u; ++i) EXPECT_EQ_I32(mono_s16[i], 0);

    memset(stereo_f32, 0xAA, sizeof(stereo_f32));
    rdx_pcm_render_capture(NULL, 2u, stereo_f32, 2u, 1u, 32768u, 0u);
    for (uint32_t i = 0; i < 4u; ++i) EXPECT_EQ_U64(stereo_f32[i], 0u);

    memset(mono_s16, 0xAA, sizeof(mono_s16));
    rdx_pcm_render_capture(NULL, 3u, mono_s16, 1u, 0u, 32768u, 0u);
    for (uint32_t i = 0; i < 3u; ++i) EXPECT_EQ_I32(mono_s16[i], 0);
}

int main(void) {
    test_abi_layout_and_constants();
    test_wrap_around_fifo_and_telemetry();
    test_disarm_fade_to_zero_and_scrub();
    test_underrun_fade_zero_fill_and_recovery();
    test_overrun_drops_oldest_and_accounts_all_frames();
    test_hard_reset_immediate_zero();
    test_flush_scrubs_and_fades_while_staying_armed();
    test_f32_write_disarmed_wrap_and_overruns();
    test_integer_pcm_conversions_and_capture_render();

    if (g_failures != 0) {
        fprintf(stderr, "FAILED with %d assertion failure(s)\n", g_failures);
        return EXIT_FAILURE;
    }
    printf("PASS: all Windows virtmic ABI and ring buffer tests passed\n");
    return EXIT_SUCCESS;
}
