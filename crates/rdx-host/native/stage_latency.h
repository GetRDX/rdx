#ifndef RDX_STAGE_LATENCY_H
#define RDX_STAGE_LATENCY_H
#include <stdatomic.h>
#include <stdint.h>

/* A lock-free latency histogram with 1 ms buckets. One thread records while another
   summarizes; the summary is approximate while recording continues. */
#define RDX_LATENCY_BUCKET_US 1000
#define RDX_LATENCY_BUCKETS 256

typedef struct {
    _Atomic uint64_t buckets[RDX_LATENCY_BUCKETS];
    _Atomic int64_t max_us;
} rdx_latency_histogram;

/* Percentiles are bucket upper edges, capped at the exact maximum; the last bucket
   collects everything from 255 ms and reports the maximum. */
typedef struct {
    uint64_t count;
    int64_t p50_us, p90_us, max_us;
} rdx_latency_summary;

static inline void rdx_latency_record(rdx_latency_histogram *histogram, int64_t latency_us) {
    if (latency_us < 0) latency_us = 0;
    int64_t bucket = latency_us / RDX_LATENCY_BUCKET_US;
    if (bucket >= RDX_LATENCY_BUCKETS) bucket = RDX_LATENCY_BUCKETS - 1;
    atomic_fetch_add_explicit(&histogram->buckets[bucket], 1, memory_order_relaxed);
    int64_t max = atomic_load_explicit(&histogram->max_us, memory_order_relaxed);
    while (latency_us > max && !atomic_compare_exchange_weak_explicit(&histogram->max_us, &max,
        latency_us, memory_order_relaxed, memory_order_relaxed)) {}
}

static inline int64_t rdx_latency_percentile(const uint64_t *buckets, uint64_t count,
    int64_t max_us, uint64_t percent) {
    uint64_t rank = (count * percent + 99) / 100, seen = 0;
    for (int64_t bucket = 0; bucket < RDX_LATENCY_BUCKETS - 1; bucket++) {
        seen += buckets[bucket];
        if (seen >= rank) {
            int64_t edge = (bucket + 1) * RDX_LATENCY_BUCKET_US;
            return edge < max_us ? edge : max_us;
        }
    }
    return max_us;
}

static inline rdx_latency_summary rdx_latency_summarize(rdx_latency_histogram *histogram) {
    uint64_t buckets[RDX_LATENCY_BUCKETS], count = 0;
    for (int bucket = 0; bucket < RDX_LATENCY_BUCKETS; bucket++) {
        buckets[bucket] = atomic_load_explicit(&histogram->buckets[bucket], memory_order_relaxed);
        count += buckets[bucket];
    }
    rdx_latency_summary summary = {0};
    if (count == 0) return summary;
    summary.count = count;
    summary.max_us = atomic_load_explicit(&histogram->max_us, memory_order_relaxed);
    summary.p50_us = rdx_latency_percentile(buckets, count, summary.max_us, 50);
    summary.p90_us = rdx_latency_percentile(buckets, count, summary.max_us, 90);
    return summary;
}
#endif
