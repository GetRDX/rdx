// The Windows Direct media frame journal and latest sample (docs/direct.md §11.3, §13.5), free of Windows APIs so
// windows-harness/journal-test.cc covers them. Shared by the receive, decode, render and JavaScript threads.
#pragma once

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
#include <mutex>
#include <optional>
#include <vector>

namespace rdx_windows {

enum class EntryState : uint8_t { kSubmitted, kDecoded, kPresented, kNotPresented, kSkipped, kFailed };

// One delivered frame. Times are milliseconds on the addon clock; NaN is unknown and reaches JavaScript as null.
struct JournalEntry {
  uint64_t seq = 0;  // Addon-wide and increasing; frame ids restart with each attempt.
  uint32_t frame_id = 0;
  bool key = false;
  uint32_t bytes = 0, width = 0, height = 0;
  double capture_ms = NAN, encoded_ms = NAN, sent_first_ms = NAN, sent_last_ms = NAN;
  double recv_first_ms = NAN, recv_last_ms = NAN, complete_ms = NAN, submitted_ms = NAN;
  double decoded_ms = NAN, presented_ms = NAN, glass_ms = NAN, luma = NAN, clock_error_ms = NAN;
  EntryState state = EntryState::kSubmitted;
};

// A ring of the newest 512 entries. An entry is taken once settled (presented, not presented, skipped or failed)
// or 1 s after submission, as the tee journal does.
class Journal {
 public:
  static constexpr size_t kSize = 512;
  static constexpr double kSettleMs = 1000;

  void Add(const JournalEntry& entry) {
    std::lock_guard<std::mutex> guard(mutex_);
    entries_[entry.seq % kSize] = entry;
  }

  template <typename Change>
  void Update(uint64_t seq, Change&& change) {
    std::lock_guard<std::mutex> guard(mutex_);
    JournalEntry& entry = entries_[seq % kSize];
    if (entry.seq == seq && seq != 0) change(entry);
  }

  std::vector<JournalEntry> Take(double now_ms) {
    std::lock_guard<std::mutex> guard(mutex_);
    std::vector<JournalEntry> taken;
    for (JournalEntry& entry : entries_) {
      if (entry.seq == 0) continue;
      const bool settled = entry.state != EntryState::kSubmitted && entry.state != EntryState::kDecoded;
      if (!settled && !(now_ms - entry.submitted_ms >= kSettleMs)) continue;
      taken.push_back(entry);
      entry = JournalEntry{};
    }
    std::sort(taken.begin(), taken.end(), [](const JournalEntry& a, const JournalEntry& b) { return a.seq < b.seq; });
    return taken;
  }

 private:
  std::mutex mutex_;
  std::array<JournalEntry, kSize> entries_{};
};

struct Sample {
  uint32_t frame_id = 0;
  double luma = NAN;  // NaN when no probe rect is set
  double decoded_ms = 0;
};

// The newest decoded frame's probe-rect luma, for the latency probe's dm_sample.
class LatestSample {
 public:
  void Set(uint32_t frame_id, double luma, double decoded_ms) {
    std::lock_guard<std::mutex> guard(mutex_);
    sample_ = Sample{frame_id, luma, decoded_ms};
  }
  void Clear() {
    std::lock_guard<std::mutex> guard(mutex_);
    sample_.reset();
  }
  std::optional<Sample> Get() {
    std::lock_guard<std::mutex> guard(mutex_);
    return sample_;
  }

 private:
  std::mutex mutex_;
  std::optional<Sample> sample_;
};

}  // namespace rdx_windows
