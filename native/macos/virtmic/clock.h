/* Shared monotonic zero-timestamp clock for Device A (input) and Device B (sink).
 *
 * Uses exact 128-bit integer arithmetic derived from mach_absolute_time() and
 * mach_timebase_info so both devices report the exact same sample-time timeline
 * with zero cumulative floating-point drift.
 *
 * Real-time contract:
 *   - rdx_clock_zero_timestamp() and rdx_clock_zero_timestamp_at() take no mutex,
 *     allocate nothing, and make no syscalls (only lock-free multi-slot snapshot
 *     + mach_absolute_time; never spins on a preempted writer).
 */
#ifndef RDX_VIRTMIC_CLOCK_H
#define RDX_VIRTMIC_CLOCK_H

#include "rdx_virtmic_abi.h"

#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    RDX_VIRTMIC_CLOCK_SLOTS = 4u,
};

typedef struct rdx_virtmic_clock_slot {
    _Atomic uint64_t anchor_host_time;
    _Atomic uint64_t seed;
    _Atomic bool running;
} rdx_virtmic_clock_slot_t;

typedef struct rdx_virtmic_clock {
    /* Immutable after init. */
    uint32_t timebase_numer;
    uint32_t timebase_denom;
    uint32_t sample_rate_hz;
    uint32_t zero_ts_period;

    /* Multi-slot snapshot ring (writers serialize under driver mutex).
     * Writers fill the next inactive slot and advance `version` with release
     * semantics so RT readers never spin on a preempted writer. */
    _Atomic uint64_t version;
    rdx_virtmic_clock_slot_t slots[RDX_VIRTMIC_CLOCK_SLOTS];
} rdx_virtmic_clock_t;

/* Initializes the clock with explicit timebase numer/denom (or calls mach_timebase_info
 * if numer == 0 || denom == 0). Returns true on success. */
bool rdx_clock_init(rdx_virtmic_clock_t *clk, uint32_t numer, uint32_t denom);

/* Anchors the clock at `now_host_time` (or mach_absolute_time() if 0) and advances the
 * clock seed. Call under control mutex when total active IO transitions 0 -> 1. */
void rdx_clock_start(rdx_virtmic_clock_t *clk, uint64_t now_host_time);

/* Marks the clock stopped. Call under control mutex when total active IO transitions 1 -> 0. */
void rdx_clock_stop(rdx_virtmic_clock_t *clk);

/* Computes the current zero timestamp at an explicit mach tick `now_host_time` (RT-safe). */
void rdx_clock_zero_timestamp_at(const rdx_virtmic_clock_t *clk,
                                 uint64_t now_host_time,
                                 double *out_sample_time,
                                 uint64_t *out_host_time,
                                 uint64_t *out_seed);

/* Computes the current zero timestamp using mach_absolute_time() (RT-safe). */
void rdx_clock_zero_timestamp(const rdx_virtmic_clock_t *clk,
                              double *out_sample_time,
                              uint64_t *out_host_time,
                              uint64_t *out_seed);

#ifdef __cplusplus
}
#endif

#endif /* RDX_VIRTMIC_CLOCK_H */
