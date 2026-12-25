/*
 * Portable fixed-capacity mono PCM ring buffer with click-free 5 ms
 * linear fade-to-zero on disarm/underrun and pure-integer S16 <-> IEEE-754
 * float32 conversion (zero FPU/SSE/NEON instructions for KMDF HVCI safety).
 *
 * Locking is owned by the caller (WDFSPINLOCK in KMDF; single-threaded in
 * host unit tests) so this module has zero OS dependencies and compiles
 * cleanly under both WDK kernel mode (POOL_NX_OPTIN) and macOS/Linux C11.
 */

#ifndef RDX_VIRTMIC_RINGBUF_H
#define RDX_VIRTMIC_RINGBUF_H

#include "public_ioctl.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct _RDX_PCM_RINGBUF {
    rdx_u32_t capacity;
    rdx_u32_t read_idx;
    rdx_u32_t write_idx;
    rdx_u32_t fill;
    rdx_u32_t armed;
    rdx_u32_t fade_total;
    rdx_u32_t fade_remaining;
    rdx_i16_t fade_start_sample;
    rdx_i16_t last_sample;
    rdx_u64_t wavert_position_frames;
    rdx_u64_t underruns;
    rdx_u64_t overruns;
    rdx_i16_t samples[RDX_VIRTMIC_RING_CAPACITY_FRAMES];
} RDX_PCM_RINGBUF, *PRDX_PCM_RINGBUF;

/*
 * Initializes the ring buffer in a disarmed, zeroed state.
 * capacity_frames is clamped to [1, RDX_VIRTMIC_RING_CAPACITY_FRAMES].
 * fade_frames is clamped to [0, RDX_VIRTMIC_RING_CAPACITY_FRAMES].
 */
void rdx_ringbuf_init(
    RDX_PCM_RINGBUF *rb,
    rdx_u32_t capacity_frames,
    rdx_u32_t fade_frames
);

/* Arms the ring buffer for audio writes and reads. */
void rdx_ringbuf_arm(RDX_PCM_RINGBUF *rb);

/*
 * Disarms the ring buffer:
 *   - Scrubs all queued PCM samples to zero and resets fill to 0.
 *   - If the previous output sample was non-zero, arms a linear fade-to-zero
 *     over fade_total frames (5 ms = 240 frames at 48 kHz) so the WaveRT
 *     capture stream ramps silently to zero without an audible click.
 */
void rdx_ringbuf_disarm(RDX_PCM_RINGBUF *rb);

/*
 * Flushes queued PCM samples without changing armed state, arming a fade-to-zero
 * if last_sample was non-zero.
 */
void rdx_ringbuf_flush(RDX_PCM_RINGBUF *rb);

/*
 * Unconditional hard reset for feeder handle close / process termination:
 * disarms, clears any active fade, resets last_sample to 0, and securely zeroes
 * all buffered PCM so the very next WaveRT capture tick emits exact zeros.
 */
void rdx_ringbuf_hard_reset(RDX_PCM_RINGBUF *rb);

/*
 * Enqueues mono S16 PCM frames. Returns the number of frames written into the
 * ring (0 when disarmed or frame_count == 0). If the ring would overflow, the
 * oldest frames are dropped to preserve the freshest voice audio and every
 * dropped frame is counted in rb->overruns.
 */
rdx_u32_t rdx_ringbuf_write_s16(
    RDX_PCM_RINGBUF *rb,
    const rdx_i16_t *in_samples,
    rdx_u32_t frame_count
);

/*
 * Enqueues mono IEEE-754 float32 PCM frames represented as raw 32-bit patterns
 * (converted via pure integer bit arithmetic with NaN/Inf/clamp protection).
 */
rdx_u32_t rdx_ringbuf_write_f32_bits(
    RDX_PCM_RINGBUF *rb,
    const rdx_u32_t *in_f32_bits,
    rdx_u32_t frame_count
);

/*
 * Reads frame_count mono S16 frames for the WaveRT capture stream:
 *   - Always advances rb->wavert_position_frames by frame_count.
 *   - When armed and buffered data covers frame_count, emits buffered samples.
 *   - When armed and buffered data is short, emits available samples, increments
 *     rb->underruns by 1, ramps linearly to zero over fade_total frames, and
 *     fills the rest with exact zeros.
 *   - When disarmed, completes any active fade-to-zero and fills the rest with
 *     exact zeros without incrementing rb->underruns.
 */
void rdx_ringbuf_read_mono_s16(
    RDX_PCM_RINGBUF *rb,
    rdx_i16_t *out_samples,
    rdx_u32_t frame_count
);

/* Captures a consistent telemetry snapshot for IOCTL_RDX_VIRTMIC_WRITE_PCM. */
void rdx_ringbuf_snapshot_telemetry(
    const RDX_PCM_RINGBUF *rb,
    RDX_VIRTMIC_WRITE_PCM_RESULT *out_result
);

/*
 * Pure-integer IEEE-754 binary32 conversion helpers (zero FPU/SSE/NEON use).
 *   rdx_pcm_s16_to_f32_bits: exact mapping s -> (float)s / 32768.0f.
 *   rdx_pcm_f32_bits_to_s16: clamps to [-1.0, +1.0], treats NaN/subnormal as 0.
 */
rdx_u32_t rdx_pcm_s16_to_f32_bits(rdx_i16_t sample);
rdx_i16_t rdx_pcm_f32_bits_to_s16(rdx_u32_t bits);

/*
 * Converts a KS/ACX volume level (1/65536 dB, in [-96*65536, 0]) to a Q15
 * linear amplitude gain in [0, 32768] using pure integer arithmetic.
 * Values >= 0 return 32768 (unity); values <= -96 dB return 0.
 */
rdx_u32_t rdx_pcm_db_q16_to_linear_q15(rdx_i32_t volume_db_q16);

/*
 * Renders mono S16 samples into the target WaveRT capture buffer with mute and
 * Q15 linear gain applied. Supports 1 or 2 channels (dual-mono duplication) and
 * S16 or IEEE-754 float32 output formats.
 */
void rdx_pcm_render_capture(
    const rdx_i16_t *in_mono,
    rdx_u32_t frame_count,
    void *out_buffer,
    rdx_u16_t channels,
    rdx_u32_t is_float32,
    rdx_u32_t gain_q15,
    rdx_u32_t muted
);

#ifdef __cplusplus
}
#endif

#endif /* RDX_VIRTMIC_RINGBUF_H */
