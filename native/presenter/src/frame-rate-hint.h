// The refresh rate a variable-refresh display is asked for while a stream presents (docs/native-presenter.md, "Variable
// refresh"). The presenter presents each frame as it decodes, with display sync off, and Core Animation chooses a
// ProMotion display's refresh from the rates its display links and animations ask for: a window that only presents
// drawables may be refreshed at less than the stream's rate. The platform part asks with a display link's
// preferredFrameRateRange; this decides that range from the frames drawn, and when to stop asking, so that a still
// stream leaves the display free to slow down. Pure: the platform part supplies the times and the display's maximum.
#pragma once

#include <algorithm>
#include <array>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <mutex>

namespace rdx_present {

// The least a display is asked for on plugged-in LAN: at or below it there is nothing to gain over the display's own choice.
constexpr double kFrameRateFloorHz = 60;
// The least a ProMotion display is asked for when power-saving harmonic step-down is active.
constexpr double kHarmonicFloorHz = 24;
// The stream's rate is measured over the frames drawn this long before now.
constexpr int64_t kFrameRateWindowUs = 500000;
// A stream with no frame drawn for this long is still, and the link stops asking.
constexpr int64_t kStillAfterUs = 250000;
// Hysteresis around ProMotion harmonic steps (+/-3 Hz) so 60 fps arrival jitter does not oscillate 60 <-> 80 Hz.
constexpr double kHarmonicHysteresisHz = 3.0;
// Slack above a lower harmonic step when stepping down so a steady stream at that step (e.g. 60.0 fps) cleanly
// steps down from a higher step (e.g. 80 Hz) while staying separated from the +3 Hz step-up threshold.
constexpr double kHarmonicStepDownSlackHz = 1.0;
// Sustained dwell before switching a latched harmonic refresh step.
constexpr int64_t kHarmonicDwellUs = 500000;

// Clean ProMotion harmonic step (120 Hz family: 24, 30, 40, 48, 60, 80, 120) at or above `rate`, capped at
// `display_max_hz`. When `current_hz > 0`, applies +/-kHarmonicHysteresisHz hysteresis: stepping up past
// `current_hz` requires `rate > current_hz + kHarmonicHysteresisHz`, and stepping down to a lower step requires
// `rate <= current_hz - kHarmonicHysteresisHz` and `rate <= step + kHarmonicStepDownSlackHz`. Used only when
// power saving is active so plugged-in LAN keeps full display_max_hz for lowest scanout.
inline double HarmonicRefreshHz(double rate, double display_max_hz, double current_hz = 0) {
  if (!(display_max_hz > 0)) return 0;
  constexpr double kSteps[] = {24.0, 30.0, 40.0, 48.0, 60.0, 80.0, 120.0};
  if (!(rate > 0)) return std::min(kHarmonicFloorHz, display_max_hz);
  const auto pick = [&](double margin) {
    for (double step : kSteps) {
      if (step >= display_max_hz) return display_max_hz;
      if (rate <= step + margin) return step;
    }
    return display_max_hz;
  };
  if (!(current_hz > 0)) return pick(kHarmonicHysteresisHz);
  const double held = std::min(current_hz, display_max_hz);
  if (rate > held + kHarmonicHysteresisHz) {
    const double up = pick(kHarmonicHysteresisHz);
    return up > held ? up : held;
  }
  if (rate <= held - kHarmonicHysteresisHz) {
    for (double step : kSteps) {
      if (step >= held) break;
      if (rate <= step + kHarmonicStepDownSlackHz) return step;
    }
  }
  return held;
}

enum class FrameRateState : uint8_t {
  kOff,       // the display cannot refresh faster than the floor (fixed refresh, or 60 Hz at most): nothing to ask
  kSleeping,  // no stream arrives: the link pauses, and the next frame drawn wakes it
  kAsking,    // a stream arrives: the link asks for the range below
};

struct FrameRateHint {
  FrameRateState state = FrameRateState::kSleeping;
  float minimum = 0, preferred = 0, maximum = 0;  // Hz; set only while kAsking
};

// The frames drawn and the link's state. Drawn from the render queue, the rest from the link's thread; one lock, held
// only to read or write these few fields.
class FrameCadence {
 public:
  // Above this many frames in kFrameRateWindowUs (256 a second), the rate is the newest ones'.
  static constexpr size_t kFrames = 128;

  // A frame was drawn at now_us (the mach host clock, in µs). True when the link sleeps and must be woken: once for
  // each sleep, not for each frame, and never while the display is off.
  bool Drawn(int64_t now_us) {
    std::lock_guard<std::mutex> guard(mutex_);
    frames_[next_] = now_us;
    next_ = (next_ + 1) % kFrames;
    count_ = std::min(count_ + 1, kFrames);
    if (state_ != FrameRateState::kSleeping) return false;
    state_ = FrameRateState::kAsking;  // until the woken link's Hint says otherwise
    return true;
  }

  // What to ask the display for at now_us; `display_max_hz` is the display's maximum refresh rate, 0 for a display
  // whose refresh does not vary, `cap_hz` the viewer's frame-rate cap (rdx_presenter_set_frame_rate_cap), 0 for none,
  // and `harmonic_step_down` enables stepping down to a harmonic multiple of the stream's measured rate for battery /
  // Low Power Mode / metered low-fps streams. kSleeping and kOff mean the link pauses. A single frame is no stream:
  // the host re-encodes a still screen about once a second.
  FrameRateHint Hint(int64_t now_us, double display_max_hz, uint32_t cap_hz = 0, bool harmonic_step_down = false) {
    std::lock_guard<std::mutex> guard(mutex_);
    FrameRateHint hint;
    if (!(display_max_hz > kFrameRateFloorHz)) {
      state_ = hint.state = FrameRateState::kOff;
      ResetHarmonicLocked();
      return hint;
    }
    const double rate = RateLocked(now_us);
    if (!(rate > 0)) {
      state_ = hint.state = FrameRateState::kSleeping;
      ResetHarmonicLocked();
      return hint;
    }
    state_ = hint.state = FrameRateState::kAsking;
    // On plugged-in LAN, ask for the panel's top refresh whatever the incoming rate: a frame reaches the glass sooner
    // at 120 Hz (~4.15 ms average scanout). A cap lowers it, and when power-saving harmonic step-down is enabled
    // (Low Power Mode, battery, thermal pressure, or metered low-fps), step down to a clean harmonic of `rate` with
    // +/-3 Hz hysteresis and a dwell window so arrival jitter does not oscillate refresh hints.
    const double limit = cap_hz > 0 ? std::min(static_cast<double>(cap_hz), display_max_hz) : display_max_hz;
    double top = limit;
    if (harmonic_step_down) {
      if (!(harmonic_hz_ > 0)) {
        harmonic_hz_ = HarmonicRefreshHz(rate, display_max_hz);
        harmonic_pending_hz_ = 0;
        harmonic_pending_since_us_ = 0;
      } else {
        if (harmonic_hz_ > display_max_hz) harmonic_hz_ = display_max_hz;
        const double desired = HarmonicRefreshHz(rate, display_max_hz, harmonic_hz_);
        if (desired == harmonic_hz_) {
          harmonic_pending_hz_ = 0;
          harmonic_pending_since_us_ = 0;
        } else if (desired != harmonic_pending_hz_) {
          harmonic_pending_hz_ = desired;
          harmonic_pending_since_us_ = now_us;
        } else if (now_us - harmonic_pending_since_us_ >= kHarmonicDwellUs) {
          harmonic_hz_ = desired;
          harmonic_pending_hz_ = 0;
          harmonic_pending_since_us_ = 0;
        }
      }
      top = std::min(harmonic_hz_, limit);
    } else {
      ResetHarmonicLocked();
    }
    hint.maximum = static_cast<float>(top);
    hint.preferred = hint.maximum;
    const double floor_hz = harmonic_step_down ? std::min(kHarmonicFloorHz, top) : std::min(kFrameRateFloorHz, top);
    hint.minimum = static_cast<float>(floor_hz);
    return hint;
  }

  // The view moved to another display or the display changed mode: an off link decides again at the next frame.
  void DisplayChanged() {
    std::lock_guard<std::mutex> guard(mutex_);
    if (state_ == FrameRateState::kOff) state_ = FrameRateState::kSleeping;
    ResetHarmonicLocked();
  }

 private:
  void ResetHarmonicLocked() {
    harmonic_hz_ = 0;
    harmonic_pending_hz_ = 0;
    harmonic_pending_since_us_ = 0;
  }
  // Frames a second over the frames of the last kFrameRateWindowUs; 0 when the newest is kStillAfterUs old or fewer
  // than two lie in the window.
  double RateLocked(int64_t now_us) const {
    if (count_ == 0) return 0;
    const int64_t newest = frames_[(next_ + kFrames - 1) % kFrames];
    if (now_us - newest >= kStillAfterUs) return 0;
    size_t in_window = 0;
    int64_t oldest = newest;
    for (size_t back = 1; back <= count_; ++back) {
      const int64_t at = frames_[(next_ + kFrames - back) % kFrames];
      if (now_us - at > kFrameRateWindowUs) break;
      oldest = at;
      ++in_window;
    }
    if (in_window < 2) return 0;
    // Frames drawn in the same microsecond: as fast as can be told.
    if (newest <= oldest) return std::numeric_limits<double>::infinity();
    return static_cast<double>(in_window - 1) * 1e6 / static_cast<double>(newest - oldest);
  }

  std::mutex mutex_;
  std::array<int64_t, kFrames> frames_{};
  size_t next_ = 0, count_ = 0;
  FrameRateState state_ = FrameRateState::kSleeping;
  double harmonic_hz_ = 0;
  double harmonic_pending_hz_ = 0;
  int64_t harmonic_pending_since_us_ = 0;
};

}  // namespace rdx_present
