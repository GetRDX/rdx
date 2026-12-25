#include "stage_latency.h"
#include <assert.h>
#include <stdio.h>

int main(void) {
    static rdx_latency_histogram empty;
    rdx_latency_summary none = rdx_latency_summarize(&empty);
    assert(none.count == 0 && none.p50_us == 0 && none.p90_us == 0 && none.max_us == 0);

    static rdx_latency_histogram ages;
    /* 1..100 ms: p50 is in the 50 ms bucket and p90 in the 90 ms bucket. */
    for (int64_t ms = 1; ms <= 100; ms++) rdx_latency_record(&ages, ms * 1000 + 400);
    rdx_latency_summary summary = rdx_latency_summarize(&ages);
    assert(summary.count == 100);
    assert(summary.p50_us == 51000 && summary.p90_us == 91000);
    assert(summary.max_us == 100400);

    /* Values beyond the last bucket count there, and the maximum stays exact. */
    static rdx_latency_histogram tail;
    rdx_latency_record(&tail, 5000);
    rdx_latency_record(&tail, 9000000);
    rdx_latency_record(&tail, -30);
    summary = rdx_latency_summarize(&tail);
    assert(summary.count == 3);
    assert(summary.p50_us == 6000);
    assert(summary.p90_us == 9000000);
    assert(summary.max_us == 9000000);
    puts("stage latency checks passed");
    return 0;
}
