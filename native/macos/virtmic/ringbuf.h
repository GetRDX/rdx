/* Lock-free C11 single-producer single-consumer (SPSC) Float32 audio ring buffer
 * with a 5 ms linear ramp-to-zero on disarm or underrun.
 *
 * Real-time contract:
 *   - rdx_ringbuf_write() (single producer, Device B MixOutput) and
 *     rdx_ringbuf_read()  (single consumer, Device A ReadInput) perform zero heap
 *     allocations, zero locks, zero syscalls, and zero ObjC/Swift calls.
 *   - rdx_ringbuf_request_reset() may be called from any control thread (e.g. StopIO
 *     or RemoveDeviceClient) without taking a lock; the consumer immediately drops
 *     buffered audio and outputs exact 0.0f on its next read.
 *   - rdx_ringbuf_zero_storage() zeroes sample RAM and resets indices; call only
 *     when neither producer nor consumer IO is running.
 */
#ifndef RDX_VIRTMIC_RINGBUF_H
#define RDX_VIRTMIC_RINGBUF_H

#include "rdx_virtmic_abi.h"

#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

_Static_assert((RDX_VIRTMIC_RING_CAPACITY_FRAMES & (RDX_VIRTMIC_RING_CAPACITY_FRAMES - 1u)) == 0u,
               "ring buffer capacity must be a power of two");
_Static_assert(ATOMIC_LLONG_LOCK_FREE == 2, "64-bit atomics must be lock-free");

typedef struct rdx_ringbuf {
    /* Producer-owned write cursor (monotonically increasing frame count). */
    _Atomic uint64_t write_pos;
    /* Consumer-owned read cursor (monotonically increasing frame count). */
    _Atomic uint64_t read_pos;
    /* Incremented by control thread on crash/StopIO reset so consumer snaps to silence. */
    _Atomic uint64_t reset_gen;

    /* Diagnostics counters (updated relaxed on RT threads, read on control thread). */
    _Atomic uint64_t frames_written;
    _Atomic uint64_t frames_read;
    _Atomic uint64_t overrun_frames;
    _Atomic uint64_t underrun_frames;

    /* Consumer-thread-only ramp & reset tracking state. */
    uint64_t consumer_gen;
    float last_sample;
    float ramp_start_sample;
    uint32_t ramp_remaining;
    bool was_streaming;

    /* Mono Float32 PCM storage. */
    float samples[RDX_VIRTMIC_RING_CAPACITY_FRAMES];
} rdx_ringbuf_t;

/* Initializes a ring buffer to an empty silent state. */
void rdx_ringbuf_init(rdx_ringbuf_t *rb);

/* Writes up to `frames` mono Float32 samples into the ring buffer (single producer).
 * Excess frames beyond available capacity are dropped and counted in overrun_frames.
 * Returns the number of frames actually written. */
uint32_t rdx_ringbuf_write(rdx_ringbuf_t *rb, const float *src, uint32_t frames);

/* Reads `frames` mono Float32 samples into `dst` (single consumer).
 * - If a reset was requested since the last read: drains buffered audio and outputs
 *   exact 0.0f immediately.
 * - If `armed` is false: drains buffered audio, completes a 5 ms linear ramp-to-zero
 *   from the last active sample (if any), and fills remaining samples with exact 0.0f.
 * - If `armed` is true and fewer than `frames` are available: copies available frames,
 *   increments underrun_frames, ramps remaining frames smoothly to 0.0f over 5 ms,
 *   and fills thereafter with exact 0.0f.
 * Returns the number of live PCM frames copied from the ring buffer. */
uint32_t rdx_ringbuf_read(rdx_ringbuf_t *rb, float *dst, uint32_t frames, bool armed);

/* Lock-free reset signal safe to call from any thread while IO may still be running.
 * Forces the consumer to drop all buffered frames and output exact 0.0f on next read. */
void rdx_ringbuf_request_reset(rdx_ringbuf_t *rb);

/* Zeroes sample memory and resets cursors/ramp state. Call only when both producer
 * and consumer IO are stopped. */
void rdx_ringbuf_zero_storage(rdx_ringbuf_t *rb);

/* Returns approximate currently buffered frame count (for diagnostics). */
uint32_t rdx_ringbuf_available(const rdx_ringbuf_t *rb);

#ifdef __cplusplus
}
#endif

#endif /* RDX_VIRTMIC_RINGBUF_H */
