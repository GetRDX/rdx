#include "clock.h"

#include <mach/mach_time.h>

static const uint64_t RDX_NS_PER_SEC = 1000000000ULL;

_Static_assert((RDX_VIRTMIC_CLOCK_SLOTS & (RDX_VIRTMIC_CLOCK_SLOTS - 1u)) == 0u &&
                   RDX_VIRTMIC_CLOCK_SLOTS >= 4u,
               "clock snapshot ring must be a power of two >= 4");

enum {
    RDX_CLOCK_SLOT_MASK = RDX_VIRTMIC_CLOCK_SLOTS - 1u,
};

bool rdx_clock_init(rdx_virtmic_clock_t *clk, uint32_t numer, uint32_t denom) {
    if (clk == NULL) {
        return false;
    }
    if (numer == 0u || denom == 0u) {
        mach_timebase_info_data_t info = {0u, 0u};
        if (mach_timebase_info(&info) != KERN_SUCCESS || info.numer == 0u || info.denom == 0u) {
            return false;
        }
        numer = info.numer;
        denom = info.denom;
    }
    clk->timebase_numer = numer;
    clk->timebase_denom = denom;
    clk->sample_rate_hz = RDX_VIRTMIC_SAMPLE_RATE_HZ;
    clk->zero_ts_period = RDX_VIRTMIC_ZERO_TS_PERIOD;
    atomic_init(&clk->version, 0u);
    for (uint32_t i = 0u; i < RDX_VIRTMIC_CLOCK_SLOTS; i++) {
        atomic_init(&clk->slots[i].anchor_host_time, 0u);
        atomic_init(&clk->slots[i].seed, 1u);
        atomic_init(&clk->slots[i].running, false);
    }
    return true;
}

static void publish_snapshot(rdx_virtmic_clock_t *clk,
                             uint64_t anchor_host_time,
                             uint64_t seed,
                             bool running) {
    const uint64_t cur = atomic_load_explicit(&clk->version, memory_order_relaxed);
    const uint64_t next = cur + 1u;
    rdx_virtmic_clock_slot_t *dst = &clk->slots[next & RDX_CLOCK_SLOT_MASK];
    atomic_store_explicit(&dst->anchor_host_time, anchor_host_time, memory_order_relaxed);
    atomic_store_explicit(&dst->seed, seed, memory_order_relaxed);
    atomic_store_explicit(&dst->running, running, memory_order_relaxed);
    atomic_store_explicit(&clk->version, next, memory_order_release);
    /* Prevent a subsequent publish from reordering slot reuse before this version store. */
    atomic_thread_fence(memory_order_seq_cst);
}

void rdx_clock_start(rdx_virtmic_clock_t *clk, uint64_t now_host_time) {
    if (clk == NULL) {
        return;
    }
    if (now_host_time == 0u) {
        now_host_time = mach_absolute_time();
    }
    const uint64_t cur = atomic_load_explicit(&clk->version, memory_order_relaxed);
    uint64_t next_seed =
        atomic_load_explicit(&clk->slots[cur & RDX_CLOCK_SLOT_MASK].seed, memory_order_relaxed) + 1u;
    if (next_seed == 0u) {
        next_seed = 1u;
    }
    publish_snapshot(clk, now_host_time, next_seed, true);
}

void rdx_clock_stop(rdx_virtmic_clock_t *clk) {
    if (clk == NULL) {
        return;
    }
    const uint64_t cur = atomic_load_explicit(&clk->version, memory_order_relaxed);
    const rdx_virtmic_clock_slot_t *prev = &clk->slots[cur & RDX_CLOCK_SLOT_MASK];
    const uint64_t anchor = atomic_load_explicit(&prev->anchor_host_time, memory_order_relaxed);
    const uint64_t seed = atomic_load_explicit(&prev->seed, memory_order_relaxed);
    publish_snapshot(clk, anchor, seed, false);
}

void rdx_clock_zero_timestamp_at(const rdx_virtmic_clock_t *clk,
                                 uint64_t now_host_time,
                                 double *out_sample_time,
                                 uint64_t *out_host_time,
                                 uint64_t *out_seed) {
    if (clk == NULL || out_sample_time == NULL || out_host_time == NULL || out_seed == NULL) {
        return;
    }

    uint64_t anchor = 0u;
    uint64_t seed = 1u;
    bool running = false;

    for (;;) {
        const uint64_t v1 = atomic_load_explicit(&clk->version, memory_order_acquire);
        const rdx_virtmic_clock_slot_t *src = &clk->slots[v1 & RDX_CLOCK_SLOT_MASK];
        anchor = atomic_load_explicit(&src->anchor_host_time, memory_order_relaxed);
        seed = atomic_load_explicit(&src->seed, memory_order_relaxed);
        running = atomic_load_explicit(&src->running, memory_order_relaxed);
        atomic_thread_fence(memory_order_seq_cst);
        const uint64_t v2 = atomic_load_explicit(&clk->version, memory_order_acquire);
        if ((v2 - v1) < (RDX_VIRTMIC_CLOCK_SLOTS - 1u)) {
            break;
        }
    }

    if (!running || now_host_time <= anchor) {
        *out_sample_time = 0.0;
        *out_host_time = running ? anchor : now_host_time;
        *out_seed = seed;
        return;
    }

    const uint64_t elapsed_ticks = now_host_time - anchor;
    const __uint128_t numer_rate = (__uint128_t)clk->timebase_numer * (__uint128_t)clk->sample_rate_hz;
    const __uint128_t denom_ns = (__uint128_t)clk->timebase_denom * (__uint128_t)RDX_NS_PER_SEC;

    const uint64_t elapsed_frames = (uint64_t)(((__uint128_t)elapsed_ticks * numer_rate) / denom_ns);
    const uint64_t periods = elapsed_frames / (uint64_t)clk->zero_ts_period;
    const uint64_t sample_time = periods * (uint64_t)clk->zero_ts_period;

    /* Exact corresponding host tick offset (guaranteed <= elapsed_ticks). */
    const uint64_t offset_ticks = (uint64_t)(((__uint128_t)sample_time * denom_ns) / numer_rate);

    *out_sample_time = (double)sample_time;
    *out_host_time = anchor + offset_ticks;
    *out_seed = seed;
}

void rdx_clock_zero_timestamp(const rdx_virtmic_clock_t *clk,
                              double *out_sample_time,
                              uint64_t *out_host_time,
                              uint64_t *out_seed) {
    rdx_clock_zero_timestamp_at(clk, mach_absolute_time(), out_sample_time, out_host_time, out_seed);
}
