#include "ringbuf.h"

#include <math.h>
#include <string.h>

enum {
    RDX_RING_MASK = RDX_VIRTMIC_RING_CAPACITY_FRAMES - 1u,
};

void rdx_ringbuf_init(rdx_ringbuf_t *rb) {
    if (rb == NULL) {
        return;
    }
    memset(rb->samples, 0, sizeof(rb->samples));
    atomic_init(&rb->write_pos, 0u);
    atomic_init(&rb->read_pos, 0u);
    atomic_init(&rb->reset_gen, 0u);
    atomic_init(&rb->frames_written, 0u);
    atomic_init(&rb->frames_read, 0u);
    atomic_init(&rb->overrun_frames, 0u);
    atomic_init(&rb->underrun_frames, 0u);
    rb->consumer_gen = 0u;
    rb->last_sample = 0.0f;
    rb->ramp_start_sample = 0.0f;
    rb->ramp_remaining = 0u;
    rb->was_streaming = false;
}

uint32_t rdx_ringbuf_write(rdx_ringbuf_t *rb, const float *src, uint32_t frames) {
    if (rb == NULL || src == NULL || frames == 0u) {
        return 0u;
    }

    const uint64_t w = atomic_load_explicit(&rb->write_pos, memory_order_relaxed);
    const uint64_t r = atomic_load_explicit(&rb->read_pos, memory_order_acquire);
    const uint64_t used = (w >= r) ? (w - r) : 0u;
    const uint64_t free_frames = (used < RDX_VIRTMIC_RING_CAPACITY_FRAMES)
                                     ? (RDX_VIRTMIC_RING_CAPACITY_FRAMES - used)
                                     : 0u;

    const uint32_t to_write = ((uint64_t)frames <= free_frames) ? frames : (uint32_t)free_frames;
    const uint32_t dropped = frames - to_write;

    if (to_write > 0u) {
        const uint32_t start = (uint32_t)(w & RDX_RING_MASK);
        const uint32_t first = RDX_VIRTMIC_RING_CAPACITY_FRAMES - start;
        if (to_write <= first) {
            memcpy(&rb->samples[start], src, (size_t)to_write * sizeof(float));
        } else {
            memcpy(&rb->samples[start], src, (size_t)first * sizeof(float));
            memcpy(&rb->samples[0], src + first, (size_t)(to_write - first) * sizeof(float));
        }
        atomic_store_explicit(&rb->write_pos, w + to_write, memory_order_release);
        atomic_fetch_add_explicit(&rb->frames_written, to_write, memory_order_relaxed);
    }

    if (dropped > 0u) {
        atomic_fetch_add_explicit(&rb->overrun_frames, dropped, memory_order_relaxed);
    }

    return to_write;
}

static void fill_ramp_or_zero(rdx_ringbuf_t *rb, float *dst, uint32_t count) {
    if (!isfinite(rb->ramp_start_sample)) {
        rb->ramp_remaining = 0u;
        rb->ramp_start_sample = 0.0f;
    }
    uint32_t i = 0u;
    while (i < count && rb->ramp_remaining > 0u) {
        rb->ramp_remaining--;
        const float gain = (float)rb->ramp_remaining / (float)RDX_VIRTMIC_RAMP_FRAMES;
        const float raw = rb->ramp_start_sample * gain;
        const float sample = isfinite(raw) ? raw : 0.0f;
        dst[i] = sample;
        rb->last_sample = sample;
        i++;
    }
    if (i < count) {
        memset(&dst[i], 0, (size_t)(count - i) * sizeof(float));
        rb->last_sample = 0.0f;
        rb->was_streaming = false;
    }
}

static void begin_ramp_if_needed(rdx_ringbuf_t *rb) {
    if (!isfinite(rb->last_sample)) {
        rb->last_sample = 0.0f;
    }
    if (rb->was_streaming && rb->last_sample != 0.0f && rb->ramp_remaining == 0u) {
        rb->ramp_start_sample = rb->last_sample;
        rb->ramp_remaining = RDX_VIRTMIC_RAMP_FRAMES;
    }
    rb->was_streaming = false;
}

uint32_t rdx_ringbuf_read(rdx_ringbuf_t *rb, float *dst, uint32_t frames, bool armed) {
    if (rb == NULL || dst == NULL || frames == 0u) {
        return 0u;
    }

    const uint64_t gen = atomic_load_explicit(&rb->reset_gen, memory_order_acquire);
    const uint64_t w = atomic_load_explicit(&rb->write_pos, memory_order_acquire);
    const uint64_t r = atomic_load_explicit(&rb->read_pos, memory_order_relaxed);

    if (gen != rb->consumer_gen) {
        /* Control thread triggered a crash/StopIO reset: snap to exact silence. */
        rb->consumer_gen = gen;
        if (w > r) {
            atomic_store_explicit(&rb->read_pos, w, memory_order_release);
        }
        rb->ramp_remaining = 0u;
        rb->ramp_start_sample = 0.0f;
        rb->last_sample = 0.0f;
        rb->was_streaming = false;
        memset(dst, 0, (size_t)frames * sizeof(float));
        return 0u;
    }

    if (!armed) {
        /* Muted / disarmed: discard unread samples so re-arming plays fresh audio. */
        if (w > r) {
            atomic_store_explicit(&rb->read_pos, w, memory_order_release);
        }
        begin_ramp_if_needed(rb);
        fill_ramp_or_zero(rb, dst, frames);
        return 0u;
    }

    const uint64_t avail = (w >= r) ? (w - r) : 0u;
    const uint32_t to_read = ((uint64_t)frames <= avail) ? frames : (uint32_t)avail;

    if (to_read > 0u) {
        rb->ramp_remaining = 0u;
        rb->ramp_start_sample = 0.0f;

        const uint32_t start = (uint32_t)(r & RDX_RING_MASK);
        const uint32_t first = RDX_VIRTMIC_RING_CAPACITY_FRAMES - start;
        if (to_read <= first) {
            memcpy(dst, &rb->samples[start], (size_t)to_read * sizeof(float));
        } else {
            memcpy(dst, &rb->samples[start], (size_t)first * sizeof(float));
            memcpy(dst + first, &rb->samples[0], (size_t)(to_read - first) * sizeof(float));
        }

        atomic_store_explicit(&rb->read_pos, r + to_read, memory_order_release);
        atomic_fetch_add_explicit(&rb->frames_read, to_read, memory_order_relaxed);

        const float last = dst[to_read - 1u];
        rb->last_sample = isfinite(last) ? last : 0.0f;
        rb->was_streaming = true;
    }

    if (to_read < frames) {
        const uint32_t missing = frames - to_read;
        atomic_fetch_add_explicit(&rb->underrun_frames, missing, memory_order_relaxed);
        begin_ramp_if_needed(rb);
        fill_ramp_or_zero(rb, dst + to_read, missing);
    }

    return to_read;
}

void rdx_ringbuf_request_reset(rdx_ringbuf_t *rb) {
    if (rb == NULL) {
        return;
    }
    atomic_fetch_add_explicit(&rb->reset_gen, 1u, memory_order_release);
}

void rdx_ringbuf_zero_storage(rdx_ringbuf_t *rb) {
    if (rb == NULL) {
        return;
    }
    memset(rb->samples, 0, sizeof(rb->samples));
    atomic_store_explicit(&rb->write_pos, 0u, memory_order_relaxed);
    atomic_store_explicit(&rb->read_pos, 0u, memory_order_relaxed);
    rb->consumer_gen = atomic_load_explicit(&rb->reset_gen, memory_order_relaxed);
    rb->last_sample = 0.0f;
    rb->ramp_start_sample = 0.0f;
    rb->ramp_remaining = 0u;
    rb->was_streaming = false;
}

uint32_t rdx_ringbuf_available(const rdx_ringbuf_t *rb) {
    if (rb == NULL) {
        return 0u;
    }
    const uint64_t w = atomic_load_explicit(&rb->write_pos, memory_order_acquire);
    const uint64_t r = atomic_load_explicit(&rb->read_pos, memory_order_acquire);
    if (w <= r) {
        return 0u;
    }
    const uint64_t diff = w - r;
    return (diff > RDX_VIRTMIC_RING_CAPACITY_FRAMES) ? RDX_VIRTMIC_RING_CAPACITY_FRAMES
                                                     : (uint32_t)diff;
}
