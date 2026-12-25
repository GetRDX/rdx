/*
 * Portable fixed-capacity mono PCM ring buffer implementation for RDX Windows
 * virtual microphone driver (rdx_virtmic.sys) and host unit tests.
 *
 * Uses strictly integer/fixed-point arithmetic (zero FPU/SSE/NEON instructions)
 * and zero dynamic allocation so it is HVCI-clean and safe at DISPATCH_LEVEL
 * inside KMDF spinlocks on both x64 and ARM64.
 */

#include "ringbuf.h"

#if !defined(_KERNEL_MODE)
#include <string.h>
#endif

static void rdx_copy_mem(void *dst, const void *src, rdx_size_t bytes) {
    if (bytes == 0) {
        return;
    }
#if defined(_KERNEL_MODE)
    RtlCopyMemory(dst, src, bytes);
#else
    memcpy(dst, src, bytes);
#endif
}

static void rdx_zero_mem(void *dst, rdx_size_t bytes) {
    if (bytes == 0) {
        return;
    }
#if defined(_KERNEL_MODE)
    RtlZeroMemory(dst, bytes);
#else
    memset(dst, 0, bytes);
#endif
}

static void rdx_secure_zero(void *dst, rdx_size_t bytes) {
    if (bytes == 0) {
        return;
    }
#if defined(_KERNEL_MODE)
    RtlSecureZeroMemory(dst, bytes);
#else
    volatile rdx_u8_t *p = (volatile rdx_u8_t *)dst;
    while (bytes-- > 0) {
        *p++ = 0u;
    }
#endif
}

void rdx_ringbuf_init(
    RDX_PCM_RINGBUF *rb,
    rdx_u32_t capacity_frames,
    rdx_u32_t fade_frames
) {
    if (rb == NULL) {
        return;
    }
    rdx_secure_zero(rb, sizeof(*rb));

    if (capacity_frames == 0u || capacity_frames > RDX_VIRTMIC_RING_CAPACITY_FRAMES) {
        capacity_frames = RDX_VIRTMIC_RING_CAPACITY_FRAMES;
    }
    if (fade_frames > RDX_VIRTMIC_RING_CAPACITY_FRAMES) {
        fade_frames = RDX_VIRTMIC_RING_CAPACITY_FRAMES;
    }

    rb->capacity = capacity_frames;
    rb->fade_total = fade_frames;
}

void rdx_ringbuf_arm(RDX_PCM_RINGBUF *rb) {
    if (rb == NULL) {
        return;
    }
    if (rb->armed == 0u) {
        rb->armed = 1u;
        rb->fade_remaining = 0u;
        rb->fade_start_sample = 0;
    }
}

static void rdx_ringbuf_begin_fade_locked(RDX_PCM_RINGBUF *rb) {
    if (rb->fade_total > 0u && rb->last_sample != 0 && rb->fade_remaining == 0u) {
        rb->fade_start_sample = rb->last_sample;
        rb->fade_remaining = rb->fade_total;
    } else if (rb->fade_total == 0u) {
        rb->last_sample = 0;
        rb->fade_start_sample = 0;
        rb->fade_remaining = 0u;
    }
}

void rdx_ringbuf_disarm(RDX_PCM_RINGBUF *rb) {
    if (rb == NULL) {
        return;
    }
    rb->armed = 0u;
    rdx_ringbuf_begin_fade_locked(rb);
    rdx_secure_zero(rb->samples, (rdx_size_t)rb->capacity * sizeof(rdx_i16_t));
    rb->read_idx = 0u;
    rb->write_idx = 0u;
    rb->fill = 0u;
}

void rdx_ringbuf_flush(RDX_PCM_RINGBUF *rb) {
    if (rb == NULL) {
        return;
    }
    rdx_ringbuf_begin_fade_locked(rb);
    rdx_secure_zero(rb->samples, (rdx_size_t)rb->capacity * sizeof(rdx_i16_t));
    rb->read_idx = 0u;
    rb->write_idx = 0u;
    rb->fill = 0u;
}

void rdx_ringbuf_hard_reset(RDX_PCM_RINGBUF *rb) {
    if (rb == NULL) {
        return;
    }
    rb->armed = 0u;
    rb->fade_remaining = 0u;
    rb->fade_start_sample = 0;
    rb->last_sample = 0;
    rdx_secure_zero(rb->samples, (rdx_size_t)rb->capacity * sizeof(rdx_i16_t));
    rb->read_idx = 0u;
    rb->write_idx = 0u;
    rb->fill = 0u;
}

static void rdx_ringbuf_prepare_write(
    RDX_PCM_RINGBUF *rb,
    rdx_u32_t frame_count,
    rdx_u32_t *out_skip_leading,
    rdx_u32_t *out_to_write
) {
    if (frame_count >= rb->capacity) {
        rdx_u32_t skip = frame_count - rb->capacity;
        rb->overruns += (rdx_u64_t)rb->fill + (rdx_u64_t)skip;
        rb->read_idx = 0u;
        rb->write_idx = 0u;
        rb->fill = 0u;
        *out_skip_leading = skip;
        *out_to_write = rb->capacity;
        return;
    }

    rdx_u32_t free_space = rb->capacity - rb->fill;
    if (frame_count > free_space) {
        rdx_u32_t drop = frame_count - free_space;
        rb->read_idx = (rb->read_idx + drop) % rb->capacity;
        rb->fill -= drop;
        rb->overruns += (rdx_u64_t)drop;
    }

    *out_skip_leading = 0u;
    *out_to_write = frame_count;
}

rdx_u32_t rdx_ringbuf_write_s16(
    RDX_PCM_RINGBUF *rb,
    const rdx_i16_t *in_samples,
    rdx_u32_t frame_count
) {
    if (rb == NULL || in_samples == NULL || rb->armed == 0u || frame_count == 0u || rb->capacity == 0u) {
        return 0u;
    }

    rdx_u32_t skip = 0u;
    rdx_u32_t to_write = 0u;
    rdx_ringbuf_prepare_write(rb, frame_count, &skip, &to_write);

    const rdx_i16_t *src = in_samples + skip;
    rdx_u32_t first = rb->capacity - rb->write_idx;
    if (first > to_write) {
        first = to_write;
    }

    rdx_copy_mem(&rb->samples[rb->write_idx], src, (rdx_size_t)first * sizeof(rdx_i16_t));
    if (to_write > first) {
        rdx_u32_t second = to_write - first;
        rdx_copy_mem(&rb->samples[0], src + first, (rdx_size_t)second * sizeof(rdx_i16_t));
        rb->write_idx = second;
    } else {
        rb->write_idx += first;
        if (rb->write_idx == rb->capacity) {
            rb->write_idx = 0u;
        }
    }

    rb->fill += to_write;
    return to_write;
}

rdx_u32_t rdx_ringbuf_write_f32_bits(
    RDX_PCM_RINGBUF *rb,
    const rdx_u32_t *in_f32_bits,
    rdx_u32_t frame_count
) {
    if (rb == NULL || in_f32_bits == NULL || rb->armed == 0u || frame_count == 0u || rb->capacity == 0u) {
        return 0u;
    }

    rdx_u32_t skip = 0u;
    rdx_u32_t to_write = 0u;
    rdx_ringbuf_prepare_write(rb, frame_count, &skip, &to_write);

    const rdx_u32_t *src = in_f32_bits + skip;
    rdx_u32_t idx = rb->write_idx;
    for (rdx_u32_t i = 0u; i < to_write; ++i) {
        rb->samples[idx] = rdx_pcm_f32_bits_to_s16(src[i]);
        idx++;
        if (idx == rb->capacity) {
            idx = 0u;
        }
    }

    rb->write_idx = idx;
    rb->fill += to_write;
    return to_write;
}

static void rdx_ringbuf_emit_fade_and_zeros(
    RDX_PCM_RINGBUF *rb,
    rdx_i16_t *out_samples,
    rdx_u32_t frame_count
) {
    rdx_u32_t pos = 0u;

    while (pos < frame_count && rb->fade_remaining > 0u) {
        rdx_u32_t step = rb->fade_remaining - 1u;
        rdx_i32_t scaled =
            ((rdx_i32_t)rb->fade_start_sample * (rdx_i32_t)step) / (rdx_i32_t)rb->fade_total;
        out_samples[pos] = (rdx_i16_t)scaled;
        rb->last_sample = out_samples[pos];
        rb->fade_remaining--;
        if (rb->fade_remaining == 0u) {
            rb->fade_start_sample = 0;
            rb->last_sample = 0;
        }
        pos++;
    }

    if (pos < frame_count) {
        rdx_zero_mem(&out_samples[pos], (rdx_size_t)(frame_count - pos) * sizeof(rdx_i16_t));
        rb->last_sample = 0;
    }
}

void rdx_ringbuf_read_mono_s16(
    RDX_PCM_RINGBUF *rb,
    rdx_i16_t *out_samples,
    rdx_u32_t frame_count
) {
    if (rb == NULL || out_samples == NULL || frame_count == 0u) {
        return;
    }

    rb->wavert_position_frames += (rdx_u64_t)frame_count;

    if (rb->armed == 0u) {
        rdx_ringbuf_emit_fade_and_zeros(rb, out_samples, frame_count);
        return;
    }

    rdx_u32_t avail = (rb->fill < frame_count) ? rb->fill : frame_count;
    if (avail > 0u) {
        rdx_u32_t first = rb->capacity - rb->read_idx;
        if (first > avail) {
            first = avail;
        }

        rdx_copy_mem(out_samples, &rb->samples[rb->read_idx], (rdx_size_t)first * sizeof(rdx_i16_t));
        if (avail > first) {
            rdx_u32_t second = avail - first;
            rdx_copy_mem(out_samples + first, &rb->samples[0], (rdx_size_t)second * sizeof(rdx_i16_t));
            rb->read_idx = second;
        } else {
            rb->read_idx += first;
            if (rb->read_idx == rb->capacity) {
                rb->read_idx = 0u;
            }
        }

        rb->fill -= avail;
        rb->fade_remaining = 0u;
        rb->fade_start_sample = 0;
        rb->last_sample = out_samples[avail - 1u];
    }

    if (avail < frame_count) {
        rb->underruns += 1u;
        rdx_ringbuf_begin_fade_locked(rb);
        rdx_ringbuf_emit_fade_and_zeros(rb, out_samples + avail, frame_count - avail);
    }
}

void rdx_ringbuf_snapshot_telemetry(
    const RDX_PCM_RINGBUF *rb,
    RDX_VIRTMIC_WRITE_PCM_RESULT *out_result
) {
    if (rb == NULL || out_result == NULL) {
        return;
    }
    out_result->ring_fill_frames = rb->fill;
    out_result->ring_capacity_frames = rb->capacity;
    out_result->wavert_position_frames = rb->wavert_position_frames;
    out_result->underruns = rb->underruns;
    out_result->overruns = rb->overruns;
}

rdx_u32_t rdx_pcm_s16_to_f32_bits(rdx_i16_t sample) {
    if (sample == 0) {
        return 0u;
    }

    rdx_u32_t sign = (sample < 0) ? 0x80000000u : 0u;
    rdx_u32_t mag = (sample < 0) ? (rdx_u32_t)(-(rdx_i32_t)sample) : (rdx_u32_t)sample;

    rdx_u32_t msb = 0u;
    rdx_u32_t tmp = mag;
    if (tmp >= (1u << 8)) {
        tmp >>= 8;
        msb += 8u;
    }
    if (tmp >= (1u << 4)) {
        tmp >>= 4;
        msb += 4u;
    }
    if (tmp >= (1u << 2)) {
        tmp >>= 2;
        msb += 2u;
    }
    if (tmp >= (1u << 1)) {
        msb += 1u;
    }

    /* mag / 32768 == (1 + frac) * 2^(msb - 15) => IEEE-754 biased exponent = 112 + msb. */
    rdx_u32_t exp = 112u + msb;
    rdx_u32_t frac = (mag << (23u - msb)) & 0x007FFFFFu;
    return sign | (exp << 23) | frac;
}

rdx_i16_t rdx_pcm_f32_bits_to_s16(rdx_u32_t bits) {
    rdx_u32_t sign = bits >> 31;
    rdx_u32_t exp = (bits >> 23) & 0xFFu;
    rdx_u32_t frac = bits & 0x007FFFFFu;

    if (exp == 0xFFu) {
        if (frac != 0u) {
            return 0; /* NaN -> hard zero */
        }
        return sign ? (rdx_i16_t)(-32768) : (rdx_i16_t)32767;
    }
    if (exp == 0u) {
        return 0; /* +/-0 and subnormals */
    }

    rdx_i32_t unbiased = (rdx_i32_t)exp - 127;
    if (unbiased >= 0) {
        return sign ? (rdx_i16_t)(-32768) : (rdx_i16_t)32767;
    }

    /*
     * Value is (0x00800000 | frac) * 2^(unbiased - 23).
     * Multiplying by 32768 (2^15) gives mant * 2^(unbiased - 8).
     * shift = 8 - unbiased is always >= 9 because unbiased <= -1.
     */
    rdx_u32_t shift = (rdx_u32_t)(8 - unbiased);
    if (shift >= 25u) {
        return 0;
    }

    rdx_u32_t mant = 0x00800000u | frac;
    rdx_u32_t scaled = (mant + (1u << (shift - 1u))) >> shift;

    if (sign != 0u) {
        if (scaled >= 32768u) {
            return (rdx_i16_t)(-32768);
        }
        return (rdx_i16_t)(-(rdx_i32_t)scaled);
    }

    if (scaled >= 32767u) {
        return (rdx_i16_t)32767;
    }
    return (rdx_i16_t)scaled;
}

rdx_u32_t rdx_pcm_db_q16_to_linear_q15(rdx_i32_t volume_db_q16) {
    /* Q15 linear gains for 0.0 dB down to -5.5 dB in 0.5 dB steps. */
    static const rdx_u16_t kHalfDbLut[12] = {
        32768u, 30935u, 29205u, 27571u,
        26029u, 24573u, 23198u, 21900u,
        20675u, 19519u, 18427u, 17396u
    };

    if (volume_db_q16 >= 0) {
        return 32768u;
    }
    if (volume_db_q16 <= (-96 * 65536)) {
        return 0u;
    }

    rdx_u32_t neg_half_db = (rdx_u32_t)((-(rdx_i64_t)volume_db_q16 + 16384) >> 15);
    rdx_u32_t steps_6db = neg_half_db / 12u;
    rdx_u32_t rem = neg_half_db % 12u;
    rdx_u32_t gain = (rdx_u32_t)kHalfDbLut[rem];

    /* Multiply by 10^(-6/20) ~= 16423 / 32768 for each 6 dB attenuation step. */
    while (steps_6db-- > 0u && gain > 0u) {
        gain = (gain * 16423u + 16384u) >> 15;
    }
    return gain;
}

static rdx_i16_t rdx_apply_gain_q15(rdx_i16_t sample, rdx_u32_t gain_q15) {
    if (gain_q15 >= 32768u) {
        return sample;
    }
    if (gain_q15 == 0u) {
        return 0;
    }
    rdx_i32_t scaled = ((rdx_i32_t)sample * (rdx_i32_t)gain_q15) / 32768;
    if (scaled > 32767) {
        return (rdx_i16_t)32767;
    }
    if (scaled < -32768) {
        return (rdx_i16_t)(-32768);
    }
    return (rdx_i16_t)scaled;
}

void rdx_pcm_render_capture(
    const rdx_i16_t *in_mono,
    rdx_u32_t frame_count,
    void *out_buffer,
    rdx_u16_t channels,
    rdx_u32_t is_float32,
    rdx_u32_t gain_q15,
    rdx_u32_t muted
) {
    if (out_buffer == NULL || frame_count == 0u || (channels != 1u && channels != 2u)) {
        return;
    }

    rdx_size_t sample_bytes = is_float32 ? sizeof(rdx_u32_t) : sizeof(rdx_i16_t);
    if (muted != 0u || gain_q15 == 0u || in_mono == NULL) {
        rdx_zero_mem(out_buffer, (rdx_size_t)frame_count * (rdx_size_t)channels * sample_bytes);
        return;
    }

    if (is_float32 != 0u) {
        rdx_u32_t *dst = (rdx_u32_t *)out_buffer;
        if (channels == 1u) {
            for (rdx_u32_t i = 0u; i < frame_count; ++i) {
                rdx_i16_t s = rdx_apply_gain_q15(in_mono[i], gain_q15);
                dst[i] = rdx_pcm_s16_to_f32_bits(s);
            }
        } else {
            for (rdx_u32_t i = 0u; i < frame_count; ++i) {
                rdx_i16_t s = rdx_apply_gain_q15(in_mono[i], gain_q15);
                rdx_u32_t bits = rdx_pcm_s16_to_f32_bits(s);
                dst[i * 2u] = bits;
                dst[i * 2u + 1u] = bits;
            }
        }
    } else {
        rdx_i16_t *dst = (rdx_i16_t *)out_buffer;
        if (channels == 1u) {
            for (rdx_u32_t i = 0u; i < frame_count; ++i) {
                dst[i] = rdx_apply_gain_q15(in_mono[i], gain_q15);
            }
        } else {
            for (rdx_u32_t i = 0u; i < frame_count; ++i) {
                rdx_i16_t s = rdx_apply_gain_q15(in_mono[i], gain_q15);
                dst[i * 2u] = s;
                dst[i * 2u + 1u] = s;
            }
        }
    }
}
