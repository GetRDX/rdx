// The agent's frame grab, as both presenters keep it (rdx_presenter_grab_next, rdx_presenter_windows_grab_shown): one
// request at a time, which the asking thread waits on and the thread that has the picture answers. Portable C++, no
// platform code.
//
// The answering thread's cost while nobody asks is one atomic load (IsWanted). A request that gave up is withdrawn,
// and an answer that comes too late, or for an earlier request, is freed at once, so at most one copy is ever held.
#pragma once

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdlib>
#include <mutex>

namespace rdx_present {

class GrabSlot {
 public:
  enum class Outcome { kAnswered, kTimedOut, kBusy, kClosed, kFailed };

  // The asking thread. Arms one request, calls `armed` (to wake the answering thread), and waits up to `timeout_ms`
  // for its answer. kAnswered sets *picture to memory from std::malloc, which the caller now owns; kFailed is an answer
  // without a picture.
  template <typename Armed>
  Outcome Ask(uint32_t timeout_ms, void** picture, Armed&& armed) {
    std::unique_lock<std::mutex> lock(mutex_);
    if (closed_) return Outcome::kClosed;
    if (asking_) return Outcome::kBusy;
    asking_ = true;
    has_answer_ = false;
    answer_ = nullptr;
    ticket_ = ++last_ticket_;
    wanted_.store(ticket_, std::memory_order_release);
    armed();
    answered_.wait_for(lock, std::chrono::milliseconds(timeout_ms), [&] { return has_answer_ || closed_; });
    uint64_t unclaimed = ticket_;
    wanted_.compare_exchange_strong(unclaimed, 0);
    asking_ = false;
    if (!has_answer_) return closed_ ? Outcome::kClosed : Outcome::kTimedOut;
    has_answer_ = false;
    *picture = answer_;
    answer_ = nullptr;
    return *picture ? Outcome::kAnswered : Outcome::kFailed;
  }

  // The answering thread: whether a request waits for a picture.
  bool IsWanted() const { return wanted_.load(std::memory_order_acquire) != 0; }

  // The answering thread: takes the waiting request, so that no other picture answers it, and returns its ticket; 0
  // when none waits.
  uint64_t Claim() { return IsWanted() ? wanted_.exchange(0) : 0; }

  // The answering thread: hands `picture` (from std::malloc, or null when it could not be copied) to the request
  // `ticket`. Freed here when that request has given up meanwhile.
  void Answer(uint64_t ticket, void* picture) {
    {
      std::lock_guard<std::mutex> guard(mutex_);
      if (asking_ && ticket == ticket_ && !has_answer_) {
        has_answer_ = true;
        answer_ = picture;
        answered_.notify_all();
        return;
      }
    }
    std::free(picture);
  }

  // For good: a request that waits returns kClosed, and so does every later one.
  void Close() {
    std::lock_guard<std::mutex> guard(mutex_);
    closed_ = true;
    wanted_.store(0);
    answered_.notify_all();
  }

  ~GrabSlot() { std::free(answer_); }

 private:
  std::mutex mutex_;
  std::condition_variable answered_;
  bool closed_ = false, asking_ = false, has_answer_ = false;
  void* answer_ = nullptr;
  uint64_t ticket_ = 0, last_ticket_ = 0;
  std::atomic<uint64_t> wanted_{0};
};

}  // namespace rdx_present
