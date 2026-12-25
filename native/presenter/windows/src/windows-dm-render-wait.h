// When the Windows presenter's render thread must wake on its own: the end of the fallback hold, a decoder stall
// coming due (DECODE_STALL, docs/direct.md §9.2), or the next frame-statistics poll. Kept free of Windows APIs so
// windows-harness/render-wait-test.cc covers it on a fake clock; times are microseconds on the addon clock.
#pragma once

#include <algorithm>
#include <cstdint>
#include <limits>

namespace rdx_windows {

constexpr int64_t kDecodeStallUs = 500'000;  // DECODE_STALL
// Vblank-paced fallback interval when waiting for DXGI frame statistics after the waitable
// swapchain handle is already signaled (e.g. DWM 1-vblank lag or synthetic displays without a
// waitable handle). Replaces the previous 500 Hz (2 ms) polling loop.
constexpr int64_t kStatisticsFallbackUs = 16'000;
constexpr int64_t kStatisticsMinUs = 4'000;
constexpr int64_t kStatisticsMaxUs = 16'667;
constexpr int64_t kRenderWaitNever = std::numeric_limits<int64_t>::max();
constexpr uint32_t kRenderWaitMaxMs = 1000;

inline int64_t StatisticsPollIntervalUs(uint32_t refresh_hz) {
  if (refresh_hz < 30 || refresh_hz > 240) return kStatisticsFallbackUs;
  const int64_t period_us = 1'000'000 / static_cast<int64_t>(refresh_hz);
  return std::clamp(period_us, kStatisticsMinUs, kStatisticsMaxUs);
}

struct StallClock {
  int64_t decode_waiting_since_us = 0;  // oldest handed job still without its picture; 0 when none
  int64_t receiving_since_us = 0;       // the attempt entered ACTIVE; 0 before that and once it ended
  bool reported = false;                // this attempt's stall was already reported
};

// A stall is reported once per attempt, and only for decode time the attempt itself is waiting on: a decoder that
// hung in an earlier attempt starts the new attempt's clock when that attempt starts receiving.
inline int64_t StallDeadline(const StallClock& clock) {
  if (clock.reported || !clock.decode_waiting_since_us || !clock.receiving_since_us) return kRenderWaitNever;
  return std::max(clock.decode_waiting_since_us, clock.receiving_since_us) + kDecodeStallUs;
}

inline bool StallDue(const StallClock& clock, int64_t now_us) {
  const int64_t deadline = StallDeadline(clock);
  return deadline != kRenderWaitNever && now_us >= deadline;
}

// Milliseconds to wait, rounded up so the wake lands at or after the deadline. A deadline already due gives 0, so
// callers must pass only deadlines that the pass they wake for clears.
// When `wait_by_event` is true, the swapchain's DXGI frame-latency waitable object will wake the render thread
// directly upon frame completion/vblank, so no periodic statistics polling timer is armed.
inline uint32_t RenderWaitMs(int64_t layer_deadline_us, const StallClock& clock, bool presents_pending, int64_t now_us,
                             uint32_t refresh_hz = 0, bool wait_by_event = false) {
  int64_t deadline = std::min(layer_deadline_us, StallDeadline(clock));
  if (presents_pending && !wait_by_event) {
    deadline = std::min(deadline, now_us + StatisticsPollIntervalUs(refresh_hz));
  }
  if (deadline == kRenderWaitNever) return kRenderWaitMaxMs;
  const int64_t wait = deadline - now_us;
  return wait <= 0 ? 0 : static_cast<uint32_t>(std::min<int64_t>(kRenderWaitMaxMs, (wait + 999) / 1000));
}

}  // namespace rdx_windows
