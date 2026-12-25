// The Direct media decode backlog rule (docs/direct.md §9.2), shared by the macOS and Windows presenters and free of
// platform APIs so the sanitizer tests cover it. It tracks when each decode job not yet handed to the decoder was
// queued. The backlog is exceeded when the oldest waiting job has waited DECODE_BACKLOG_WAIT, or when more than
// DECODE_BACKLOG_MAX_JOBS wait. A burst after a link blackout (several frames back to back, each decoding in a few
// milliseconds) therefore drains without a resync, while a decoder that falls behind the stream still ends in one.
// Not thread-safe: each owner guards it with its own lock.
#pragma once

#include <cstddef>
#include <cstdint>
#include <deque>

namespace rdx_present {

class DecodeBacklog {
 public:
  static constexpr int64_t kMaxWaitUs = 100000;  // DECODE_BACKLOG_WAIT
  static constexpr size_t kMaxJobs = 16;         // DECODE_BACKLOG_MAX_JOBS

  // A decode job was queued at now_us; returns its ticket (tickets rise from 1).
  uint64_t Queued(int64_t now_us) {
    waiting_.push_back(Waiting{++last_ticket_, now_us});
    return last_ticket_;
  }
  // The decoder took the job with this ticket. Jobs are handed in queue order, so older tickets are gone too.
  void Handed(uint64_t ticket) {
    while (!waiting_.empty() && waiting_.front().ticket <= ticket) waiting_.pop_front();
  }
  // One queued job was dropped (Windows drops queued non-IDR jobs and keeps the IDRs).
  void Forget(uint64_t ticket) {
    for (auto it = waiting_.begin(); it != waiting_.end(); ++it) {
      if (it->ticket == ticket) {
        waiting_.erase(it);
        return;
      }
    }
  }
  // Every queued job was dropped (macOS: a new generation makes every queued job stale). The dropped jobs may still
  // sit in the decoder's queue for a moment, but they no longer wait for the decoder and must not start a resync.
  void Dropped() { waiting_.clear(); }

  size_t waiting() const { return waiting_.size(); }
  bool Exceeded(int64_t now_us) const {
    return waiting_.size() > kMaxJobs || (!waiting_.empty() && now_us - waiting_.front().queued_us >= kMaxWaitUs);
  }

 private:
  struct Waiting {
    uint64_t ticket;
    int64_t queued_us;
  };
  std::deque<Waiting> waiting_;
  uint64_t last_ticket_ = 0;
};

}  // namespace rdx_present
