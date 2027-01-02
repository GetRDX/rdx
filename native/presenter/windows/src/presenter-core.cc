// See presenter-core.h.
#include "presenter-core.h"

#include <objbase.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <mutex>
#include <thread>
#include <utility>

#include "debug-line.h"
#include "decode-device.h"
#include "av1-parse.h"
#include "decoder-state.h"
#include "direct-media-backlog.h"
#include "grab-slot.h"
#include "graphics-device.h"
#include "h264-parse.h"
#include "hevc-parse.h"
#include "video-processor.h"
#include "windows-dm-decoder.h"
#include "windows-dm-render-wait.h"
#include "windows-dm-sps.h"

using Microsoft::WRL::ComPtr;

namespace rdx_windows {

namespace {

constexpr size_t kMaxFrameBytes = 8 * 1024 * 1024;
constexpr uint32_t kMaxFramesPerSecond = 240;
constexpr int64_t kPresentMatchWindowUs = 1'000'000;
constexpr uint32_t kRecoverDecodeBacklog = 4, kRecoverStreamError = 5;  // RECOVER reasons (§5.12)
constexpr DWORD kJoinTimeoutMs = 2000;
// The longest single wait for the surface to take a frame: a surface that never does must not hold the thread.
constexpr uint32_t kSlotTurnMs = 50;
constexpr size_t kSampleSlots = 64;
// Maximum frames pipelined in flight inside an async MFT decoder (matches Apple VideoToolbox).
constexpr size_t kMaxAsyncInFlight = 3;

double Ms(int64_t us) { return static_cast<double>(us) / 1000.0; }

StreamColour ColourOf(const rdx_h264::Sps& sps) {
  // matrix_coefficients 1 is BT.709; everything else, and untagged streams, are read as BT.601 (§8.1).
  return StreamColour{sps.has_colour && sps.matrix == 1, sps.has_colour && sps.full_range};
}

StreamColour ColourOf(const rdx_hevc::Sps& sps) {
  // The same reading of the same codes (H.265 Table E.5).
  return StreamColour{sps.has_colour && sps.matrix == 1, sps.has_colour && sps.full_range};
}

StreamColour ColourOf(const rdx_av1::SequenceHeader& sequence) {
  // matrix_coefficients 1 is BT.709 in AV1 too (AV1 §6.4.2); color_range is read whether or not a description is.
  return StreamColour{sequence.has_colour && sequence.matrix == 1, sequence.full_range};
}

struct StreamProfile {
  uint32_t profile = 0;
  uint32_t chroma = 1;
  uint32_t bit_depth = 8;
  bool operator==(const StreamProfile&) const = default;
};

StreamProfile ProfileOf(const rdx_h264::Sps& sps) {
  return StreamProfile{sps.profile_idc, sps.chroma_format_idc | (sps.separate_colour_plane ? 0x100u : 0u), 8u};
}

StreamProfile ProfileOf(const rdx_hevc::Sps& sps) {
  return StreamProfile{0u, sps.chroma_format_idc, sps.bit_depth};
}

StreamProfile ProfileOf(const rdx_av1::SequenceHeader& sequence) {
  const uint32_t chroma =
      sequence.monochrome ? 0u : (!sequence.subsampling_x && !sequence.subsampling_y ? 3u : 1u);
  const uint32_t bit_depth = sequence.high_bitdepth ? (sequence.twelve_bit ? 12u : 10u) : 8u;
  return StreamProfile{sequence.profile, chroma, bit_depth};
}

struct Job {
  enum Kind { kDecode, kKeyRequest, kDecodeFailed } kind = kDecode;
  uint64_t seq = 0, generation = 0;
  uint64_t ticket = 0;  // a decode job's, in the decode backlog
  int64_t handed_us = 0;  // host/owner clock when handed to the decoder (for stall tracking)
  uint32_t frame_id = 0, reason = 0;
  // A key frame: an H.264 IDR, an HEVC IRAP picture, or an AV1 shown key frame.
  bool idr = false;
  DecoderCodec codec = DecoderCodec::kH264;
  uint32_t width = 0, height = 0;
  StreamColour colour;
  StreamProfile profile;
  // An HEVC key frame's sps_max_num_reorder_pics, when its SPS says it; told as its decoder opens.
  std::optional<uint32_t> reorder_depth;
  // The key frame's parameter sets; only HEVC has a VPS. An AV1 key frame's sequence header OBU is its `sps`, and its
  // access unit is the temporal unit without temporal delimiters and padding.
  std::vector<uint8_t> access_unit, sps, pps, vps;
};

struct DecodedFrame {
  DecodedPicture picture;  // Media Foundation's NV12 picture
  uint64_t seq = 0, generation = 0, device_epoch = 0, decoder_epoch = 0;
  uint32_t frame_id = 0, width = 0, height = 0;
  StreamColour colour;
};

struct PendingPresent {
  uint32_t id;
  uint64_t seq, generation;
  uint32_t frame_id;
  int64_t at_us;
};

// The probe's answer for one decoded frame, in the rectangle that was in force as it was decoded.
struct SampleSlot {
  uint64_t generation = 0;
  uint32_t frame_id = 0;
  double luma = NAN;
  ProbeRect rect;
};

// Waits a bounded time for a thread; one that is stuck (a hung decoder or display) is left running with its own
// reference to the state, and can no longer report.
bool JoinBounded(std::thread& thread) {
  if (!thread.joinable()) return true;
  if (WaitForSingleObject(static_cast<HANDLE>(thread.native_handle()), kJoinTimeoutMs) == WAIT_OBJECT_0) {
    thread.join();
    return true;
  }
  thread.detach();
  return false;
}

std::mutex g_window_hooks_mutex;
WindowDisplayHooks g_window_hooks{};

WindowDisplayHooks WindowHooksFor(const rdx_presenter_windows_display& display) {
  std::lock_guard<std::mutex> guard(g_window_hooks_mutex);
  if (g_window_hooks.wait_frame_marker && display.wait_frame == g_window_hooks.wait_frame_marker)
    return g_window_hooks;
  return {};
}

}  // namespace

void RegisterWindowDisplayHooks(const WindowDisplayHooks& hooks) {
  std::lock_guard<std::mutex> guard(g_window_hooks_mutex);
  g_window_hooks = hooks;
}

struct PresenterCore::State {
  // Media Foundation for as long as the state lives. First, so that it is shut down last: a decoded picture is a
  // Media Foundation sample, and one still waiting to be drawn is let go of with the state, on whichever thread
  // drops the last reference.
  struct MediaFoundation {
    const HRESULT started = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    ~MediaFoundation() {
      if (SUCCEEDED(started)) MFShutdown();
    }
  } media_foundation;
  rdx_presenter_windows_display display{};
  WindowDisplayHooks window_hooks{};
  int64_t (*clock)() = nullptr;
  CoreEvents events;
  SurfaceOwner* owner = nullptr;
  bool closed = false;  // owner's thread

  // Reports and events. A report is made under the mutex, for the attempt it belongs to.
  std::mutex report_mutex;
  rdx_frame_reports reports{};
  bool reporting = false;
  bool attached = false;
  bool events_open = true;
  uint32_t reported_refresh_hz = 0;
  std::atomic<uint32_t> display_refresh_hz{0};
  std::atomic<uint64_t> generation{0};

  // The display's device. The owner's thread replaces it; the decode and render threads take their own reference
  // when the epoch has moved on.
  std::mutex device_mutex;
  ComPtr<ID3D11Device> device;
  uint64_t device_epoch = 0;
  std::atomic<uint64_t> lost_epoch{0};  // the device whose loss was told
  std::atomic<bool> needs_key{false};
  // HardwareCodecs' answers for HEVC, AV1 and HEVC 4:4:4, for the device of `codecs_epoch` (0: none asked yet). Under
  // codecs_mutex, which is held while a decoder is opened to find them.
  std::mutex codecs_mutex;
  uint64_t codecs_epoch = 0;
  bool decodes_hevc = false;
  bool decodes_av1 = false;
  bool decodes_hevc_444 = false;
  // Held by the render thread while it calls resize, back_buffer, present or presented, and by the owner's thread
  // while it calls device: the display's surface is never replaced under a frame that is being drawn.
  std::mutex draw_mutex;

  // Ingest, on the frame thread.
  rdx_h264::ParameterSets sets;
  rdx_hevc::ParameterSets hevc_sets;
  rdx_h264::FrameNumTracker tracker;
  bool waiting_for_key = true;
  bool key_requested = false;
  // The parameter sets of the last key frame; active_vps only after an HEVC one, active_av1 (the sequence header OBU)
  // only after an AV1 one, and the others empty then.
  std::vector<uint8_t> active_sps, active_pps, active_vps, active_av1;
  uint32_t last_width = 0, last_height = 0;
  int64_t rate_window_us = 0;
  uint32_t rate_count = 0;
  std::atomic<uint64_t> next_seq{0};
  std::atomic<uint64_t> failed_generation{0};  // set by the decode thread after a decode error

  // Decode queue.
  static constexpr size_t kMaxAccessUnitPool = 4;
  static constexpr size_t kMaxPooledAccessUnitBytes = 512 * 1024;
  std::mutex queue_mutex;
  HANDLE decode_wake = nullptr;
  std::deque<Job> queue;
  std::vector<std::vector<uint8_t>> access_unit_pool;
  rdx_present::DecodeBacklog decode_backlog;  // the decode jobs in `queue` (§9.2)
  bool queue_closing = false;
  std::atomic<bool> closing{false};

  // Decode thread.
  DecodeDevice decode;
  uint64_t decode_epoch = 0;
  uint64_t decode_open_epoch = 0;
  std::atomic<uint64_t> decoder_epoch{0};
  VideoDecoder decoder;
  DecoderCodec open_codec = DecoderCodec::kH264;
  StreamProfile open_profile;
  bool decoder_healthy = false;
  rdx_present::DecoderSession decoder_session;
  std::deque<Job> in_decoder;  // handed to the decoder, no picture yet (access units dropped)
  std::vector<DecodedPicture> pictures_;
  std::atomic<int64_t> decode_waiting_since_us{0};
  std::atomic<uint64_t> stall_reported_generation{0};
  ComPtr<ID3D11Texture2D> luma_staging;
  uint32_t luma_width = 0, luma_height = 0;
  DXGI_FORMAT luma_format = DXGI_FORMAT_UNKNOWN;

  // Render handoff.
  std::mutex render_mutex;
  std::optional<DecodedFrame> newest;
  uint64_t attempt_generation = 0;
  bool attempt_ended = false;
  int64_t attempt_receiving_us = 0;  // the attempt's frames began to arrive; 0 before
  bool new_attempt = false;
  HANDLE wake = nullptr;
  std::atomic<bool> hidden{false};
  std::atomic<bool> display_gone{false};

  std::mutex probe_mutex;
  std::optional<ProbeRect> probe;
  std::array<SampleSlot, kSampleSlots> samples{};
  size_t next_sample = 0;

  Journal journal;
  rdx_windows::LatestSample sample;
  std::atomic<uint64_t> decoded{0}, presented{0}, decode_errors{0}, key_requests{0};
  std::atomic<bool> shown{false};
  std::atomic<int64_t> presenting_us{0};
  std::atomic<int64_t> fault_onset_us{0};
#ifdef RDX_PRESENTER_DEVELOPMENT
  std::atomic<bool> fault_set{false};
  std::atomic<uint32_t> fault_after_ms{0};
#endif

  // The agent's frame grab, answered by the render thread.
  rdx_present::GrabSlot grab;

  std::thread decode_thread, render_thread;
  // Who releases the display: the owner's thread when the render thread has ended, else the render thread as it ends.
  std::mutex exit_mutex;
  bool render_done = false, release_wanted = false, released = false;

  ~State() {
    if (decode_wake) CloseHandle(decode_wake);
    if (wake) CloseHandle(wake);
  }

  int64_t Now() const { return clock(); }

  // ---- Reports and events, from any of the library's threads ----
  template <typename Call>
  void Report(uint64_t for_generation, Call&& call) {
    std::lock_guard<std::mutex> guard(report_mutex);
    if (reporting && for_generation == generation.load()) call(reports);
  }

  // Once per attempt: a decoder hung in Decode() never clears its waiting time, and a lost surface stays lost (§9.2).
  void ReportStall(uint64_t for_generation) {
    if (stall_reported_generation.exchange(for_generation) == for_generation) return;
    Report(for_generation, [](const rdx_frame_reports& r) {
      if (r.decode_stalled) r.decode_stalled(r.context);
    });
  }

  void TellPictureSize(uint32_t width, uint32_t height) {
    std::lock_guard<std::mutex> guard(report_mutex);
    if (events_open && events.picture_size) events.picture_size(events.context, width, height);
  }

  // Reports the display's refresh rate when it is known or changed. Belongs to no attempt.
  void ReportRefreshHz() {
    if (!window_hooks.refresh_hz) return;
    const uint32_t hz = window_hooks.refresh_hz(display.context);
    display_refresh_hz.store(hz, std::memory_order_relaxed);
    std::lock_guard<std::mutex> guard(report_mutex);
    if (!events_open || !attached || hz == reported_refresh_hz) return;
    reported_refresh_hz = hz;
    if (reports.display_refresh_hz) reports.display_refresh_hz(reports.context, hz);
  }

  // A lost device cannot show or decode: the attempt fails as a decoder stall does, and the owner is asked for
  // another device, once for each device.
  void DeviceLost(uint64_t epoch, uint64_t for_generation) {
    ReportStall(for_generation);
    if (lost_epoch.exchange(epoch) == epoch) return;
    std::lock_guard<std::mutex> guard(report_mutex);
    if (events_open && events.device_lost) events.device_lost(events.context);
  }

  void Enqueue(Job&& job) {
    {
      std::lock_guard<std::mutex> guard(queue_mutex);
      if (queue_closing) return;
      queue.push_back(std::move(job));
    }
    if (decode_wake) SetEvent(decode_wake);
  }

  std::vector<uint8_t> TakeAccessUnitBuffer() {
    std::lock_guard<std::mutex> guard(queue_mutex);
    if (access_unit_pool.empty()) return {};
    std::vector<uint8_t> buffer = std::move(access_unit_pool.back());
    access_unit_pool.pop_back();
    buffer.clear();
    return buffer;
  }

  void RecycleAccessUnitBufferLocked(std::vector<uint8_t>& buffer) {
    buffer.clear();
    if (buffer.capacity() == 0 || buffer.capacity() > kMaxPooledAccessUnitBytes) {
      buffer.shrink_to_fit();
      return;
    }
    if (!queue_closing && access_unit_pool.size() < kMaxAccessUnitPool) {
      access_unit_pool.push_back(std::move(buffer));
      return;
    }
    buffer.shrink_to_fit();
  }

  void RecycleAccessUnitBuffer(std::vector<uint8_t>& buffer) {
    std::lock_guard<std::mutex> guard(queue_mutex);
    RecycleAccessUnitBufferLocked(buffer);
  }

  // ---- Frame thread ----
  void EnterWaitingForKey(uint32_t frame_id, uint32_t reason, uint64_t for_generation) {
    waiting_for_key = true;
    tracker.Reset();
    if (key_requested) return;
    key_requested = true;
    Job job;
    job.kind = Job::kKeyRequest;
    job.frame_id = frame_id;
    job.reason = reason;
    job.generation = for_generation;
    Enqueue(std::move(job));
  }

  void Skip(uint64_t seq) { journal.Update(seq, [](JournalEntry& entry) { entry.state = EntryState::kSkipped; }); }

  JournalEntry EntryFor(const rdx_frame& frame, int64_t now_us) {
    JournalEntry entry;
    entry.seq = next_seq.fetch_add(1) + 1;
    entry.frame_id = frame.frame_id;
    entry.key = (frame.flags & RDX_FRAME_KEY) != 0;
    entry.bytes = static_cast<uint32_t>(frame.length);
    if (frame.has_host_times) {
      entry.capture_ms = Ms(frame.capture_us);
      entry.encoded_ms = Ms(frame.encoded_us);
      entry.sent_first_ms = Ms(frame.sent_first_us);
      entry.sent_last_ms = Ms(frame.sent_last_us);
      entry.clock_error_ms = Ms(frame.clock_error_us);
    }
    entry.recv_first_ms = Ms(frame.recv_first_us);
    entry.recv_last_ms = Ms(frame.recv_last_us);
    entry.complete_ms = Ms(frame.complete_us);
    entry.submitted_ms = Ms(now_us);
    return entry;
  }

  // The development decode_error fault: from its onset every delivered frame is reported as a decode error.
  bool DecodeFaultActive([[maybe_unused]] int64_t now_us) {
#ifdef RDX_PRESENTER_DEVELOPMENT
    if (!fault_set.load()) return false;
    const int64_t presenting = presenting_us.load();
    if (!presenting) return false;
    const int64_t onset = presenting + int64_t{fault_after_ms.load()} * 1000;
    if (now_us < onset) return false;
    int64_t unset = 0;
    fault_onset_us.compare_exchange_strong(unset, onset);
    return true;
#else
    return false;
#endif
  }

  void OnFrame(const rdx_frame& frame) {
    if (closing.load()) return;
    const int64_t now = Now();
    const uint64_t attempt = generation.load();
    if (failed_generation.exchange(0) == attempt && !waiting_for_key) {
      waiting_for_key = true;
      key_requested = true;  // the endpoint requests a key frame on decode_failed itself (§7.6)
      tracker.Reset();
    }
    // Another device decodes from here on: nothing the old one decoded is a reference any more.
    if (needs_key.exchange(false)) {
      waiting_for_key = true;
      tracker.Reset();
    }
    if (now - rate_window_us >= 1'000'000) {
      rate_window_us = now;
      rate_count = 0;
    }
    JournalEntry entry = EntryFor(frame, now);
    // A frame the presenter refuses breaks the reference chain like a loss: resync at the next key frame.
    if (++rate_count > kMaxFramesPerSecond || !frame.data || frame.length == 0 || frame.length > kMaxFrameBytes) {
      entry.state = EntryState::kSkipped;
      journal.Add(entry);
      EnterWaitingForKey(frame.frame_id, kRecoverStreamError, attempt);
      return;
    }
    if (DecodeFaultActive(now)) {
      entry.state = EntryState::kFailed;
      journal.Add(entry);
      Job job;
      job.kind = Job::kDecodeFailed;
      job.frame_id = frame.frame_id;
      job.generation = attempt;
      Enqueue(std::move(job));
      return;
    }
    // A frame names its codec; 0 is H.264, from an owner that names none (the retired Electron addon named none).
    if (frame.codec == RDX_FRAME_CODEC_HEVC) {
      OnHevcFrame(frame, entry, now, attempt, DecoderCodec::kHevc);
      return;
    }
    if (frame.codec == RDX_FRAME_CODEC_HEVC_444) {
      OnHevcFrame(frame, entry, now, attempt, DecoderCodec::kHevc444);
      return;
    }
    if (frame.codec == RDX_FRAME_CODEC_AV1) {
      OnAv1Frame(frame, entry, now, attempt);
      return;
    }
    if (frame.codec != 0 && frame.codec != RDX_FRAME_CODEC_H264) {
      entry.state = EntryState::kSkipped;
      journal.Add(entry);
      EnterWaitingForKey(frame.frame_id, kRecoverStreamError, attempt);
      return;
    }
    rdx_h264::AccessUnit unit;
    const rdx_h264::Analysis analysis = rdx_h264::AnalyzeAccessUnit(frame.data, frame.length, sets, unit);
    if (analysis == rdx_h264::Analysis::kOk) {
      entry.width = unit.sps.width;
      entry.height = unit.sps.height;
    }
    const bool usable = analysis == rdx_h264::Analysis::kOk &&
        (unit.idr || !waiting_for_key) &&
        unit.first_slice && tracker.Accept(unit.idr, unit.slice.frame_num, unit.first_slice->ref_idc, unit.sps.log2_max_frame_num) &&
        (unit.idr || (sets.sps_bytes[unit.sps_id] == active_sps && sets.pps_bytes[unit.pps_id] == active_pps));
    if (!usable) {
      entry.state = EntryState::kSkipped;
      journal.Add(entry);
      EnterWaitingForKey(frame.frame_id, kRecoverStreamError, attempt);
      return;
    }
    Job job;
    job.kind = Job::kDecode;
    job.seq = entry.seq;
    job.generation = attempt;
    job.frame_id = frame.frame_id;
    job.idr = unit.idr;
    job.width = unit.sps.width;
    job.height = unit.sps.height;
    job.colour = ColourOf(unit.sps);
    job.profile = ProfileOf(unit.sps);
    if (unit.idr) {
      waiting_for_key = false;
      key_requested = false;
      active_vps.clear();
      active_av1.clear();
      active_sps = sets.sps_bytes[unit.sps_id];
      active_pps = sets.pps_bytes[unit.pps_id];
      job.sps = active_sps;
      job.pps = active_pps;
      if (unit.sps.width != last_width || unit.sps.height != last_height) {
        last_width = unit.sps.width;
        last_height = unit.sps.height;
        TellPictureSize(last_width, last_height);
      }
    }
    // The one copy; an IDR's SPS is rewritten on the way when it lets the decoder hold pictures back.
    job.access_unit = TakeAccessUnitBuffer();
    if (!unit.idr || !AccessUnitWithoutReordering(frame.data, frame.length, job.access_unit))
      job.access_unit.assign(frame.data, frame.data + frame.length);
    Admit(std::move(job), entry, now, attempt);
  }

  // HEVC (4:2:0 and 4:4:4) follows the H.264 rules with its IRAP pictures for IDRs and without frame_num tracking:
  // the endpoint delivers no frame after a lost one until a key frame (docs/direct.md §9.2), and a picture that refers
  // to parameter sets other than its key frame's is a stream error.
  void OnHevcFrame(const rdx_frame& frame, JournalEntry& entry, int64_t now, uint64_t attempt, DecoderCodec codec) {
    rdx_hevc::AccessUnit unit;
    const bool parsed =
        rdx_hevc::AnalyzeAccessUnit(frame.data, frame.length, hevc_sets, unit) == rdx_hevc::Analysis::kOk;
    if (parsed) {
      entry.width = unit.sps.width;
      entry.height = unit.sps.height;
    }
    const bool is_key_frames = parsed && hevc_sets.vps_bytes[unit.vps_id] == active_vps &&
                               hevc_sets.sps_bytes[unit.sps_id] == active_sps &&
                               hevc_sets.pps_bytes[unit.pps_id] == active_pps;
    if (!parsed || (!unit.irap && (waiting_for_key || !is_key_frames))) {
      entry.state = EntryState::kSkipped;
      journal.Add(entry);
      EnterWaitingForKey(frame.frame_id, kRecoverStreamError, attempt);
      return;
    }
    Job job;
    job.kind = Job::kDecode;
    job.seq = entry.seq;
    job.generation = attempt;
    job.frame_id = frame.frame_id;
    job.idr = unit.irap;
    job.codec = codec;
    job.width = unit.sps.width;
    job.height = unit.sps.height;
    job.colour = ColourOf(unit.sps);
    job.profile = ProfileOf(unit.sps);
    if (unit.irap) {
      waiting_for_key = false;
      key_requested = false;
      job.reorder_depth = unit.sps.max_num_reorder_pics;
      active_vps = hevc_sets.vps_bytes[unit.vps_id];
      active_sps = hevc_sets.sps_bytes[unit.sps_id];
      active_pps = hevc_sets.pps_bytes[unit.pps_id];
      active_av1.clear();
      job.vps = active_vps;
      job.sps = active_sps;
      job.pps = active_pps;
      if (unit.sps.width != last_width || unit.sps.height != last_height) {
        last_width = unit.sps.width;
        last_height = unit.sps.height;
        TellPictureSize(last_width, last_height);
      }
    }
    // Rewrite an IRAP's HEVC SPS to sps_max_num_reorder_pics = 0 when nonzero so Media Foundation
    // never buffers DPB pictures for B-frame reordering on Direct media's zero-reorder stream.
    job.access_unit = TakeAccessUnitBuffer();
    if (!unit.irap || !HevcAccessUnitWithoutReordering(frame.data, frame.length, job.access_unit)) {
      job.access_unit.assign(frame.data, frame.data + frame.length);
    } else {
      job.reorder_depth = 0;
    }
    Admit(std::move(job), entry, now, attempt);
  }

  // AV1 follows the HEVC rules with a shown key frame, its sequence header OBU first, for the IRAP picture: a unit that
  // carries a sequence header other than its key frame's is a stream error (rdx_av1, docs/direct.md §3.4).
  void OnAv1Frame(const rdx_frame& frame, JournalEntry& entry, int64_t now, uint64_t attempt) {
    rdx_av1::TemporalUnit unit;
    const bool parsed =
        rdx_av1::AnalyzeTemporalUnit(frame.data, frame.length, active_av1, unit) == rdx_av1::Analysis::kOk;
    if (parsed) {
      entry.width = unit.sequence.width;
      entry.height = unit.sequence.height;
    }
    const bool follows_key = !active_av1.empty() &&
                             (unit.sequence_header_obu.empty() || unit.sequence_header_obu == active_av1);
    if (!parsed || (!unit.key && (waiting_for_key || !follows_key))) {
      entry.state = EntryState::kSkipped;
      journal.Add(entry);
      EnterWaitingForKey(frame.frame_id, kRecoverStreamError, attempt);
      return;
    }
    Job job;
    job.kind = Job::kDecode;
    job.seq = entry.seq;
    job.generation = attempt;
    job.frame_id = frame.frame_id;
    job.idr = unit.key;
    job.codec = DecoderCodec::kAv1;
    job.width = unit.sequence.width;
    job.height = unit.sequence.height;
    job.colour = ColourOf(unit.sequence);
    job.profile = ProfileOf(unit.sequence);
    if (unit.key) {
      waiting_for_key = false;
      key_requested = false;
      active_sps.clear();
      active_pps.clear();
      active_vps.clear();
      active_av1 = unit.sequence_header_obu;
      job.sps = active_av1;
      if (unit.sequence.width != last_width || unit.sequence.height != last_height) {
        last_width = unit.sequence.width;
        last_height = unit.sequence.height;
        TellPictureSize(last_width, last_height);
      }
    }
    job.access_unit = std::move(unit.sample);
    Admit(std::move(job), entry, now, attempt);
  }

  // Queues a decode job ingest accepted, under the decode backlog rule (§9.2).
  void Admit(Job&& job, JournalEntry& entry, int64_t now, uint64_t attempt) {
    const bool is_key = job.idr;
    const uint32_t frame_id = job.frame_id;
    journal.Add(entry);
    bool backlog = false;
    {
      std::lock_guard<std::mutex> guard(queue_mutex);
      if (queue_closing) return;
      // The backlog rule looks at the jobs already waiting; when it fires, the queued non-IDR jobs and this one, unless
      // it is an IDR, are dropped.
      backlog = decode_backlog.Exceeded(now);
      if (backlog) DropQueuedNonIdr();
      if (!backlog || is_key) {
        job.ticket = decode_backlog.Queued(now);
        queue.push_back(std::move(job));
      } else {
        RecycleAccessUnitBufferLocked(job.access_unit);
        Skip(job.seq);
      }
    }
    if (decode_wake) SetEvent(decode_wake);
    if (backlog && !is_key) EnterWaitingForKey(frame_id, kRecoverDecodeBacklog, attempt);
    else if (backlog) {
      // The IDR just queued survives the drop, so the stream resumes from it; still ask the host to know.
      Job request;
      request.kind = Job::kKeyRequest;
      request.frame_id = frame_id;
      request.reason = kRecoverDecodeBacklog;
      request.generation = attempt;
      Enqueue(std::move(request));
    }
  }

  // ---- Decode thread ----
  // Takes the display's device when it is another one than the thread holds. True when it changed.
  bool AdoptDecodeDevice() {
    ComPtr<ID3D11Device> current;
    {
      std::lock_guard<std::mutex> guard(device_mutex);
      if (device_epoch == decode_epoch) return false;
      current = device;
      decode_epoch = device_epoch;
    }
    // A frame the old device's decoder still held gets no picture any more: it is told as failed, never left
    // unanswered.
    for (const Job& waiting : in_decoder) FailJob(waiting);
    in_decoder.clear();
    pictures_.clear();
    decode_waiting_since_us.store(0);
    decoder.Close();
    decoder.ClearActivateCache();
    ++decode_open_epoch;
    decoder_epoch.fetch_add(1);
    decoder_session.Closed();
    decoder_healthy = false;
    luma_staging.Reset();
    luma_width = luma_height = 0;
    decode.Adopt(current.Get());  // a failure leaves no manager, and Decode fails each job
    return true;
  }

  // The texture and subresource that hold a decoded frame's luma, and its DXGI format (NV12, P010 or AYUV).
  ID3D11Texture2D* LumaTexture(const DecodedFrame& frame, UINT* subresource, DXGI_FORMAT* format,
                               D3D11_TEXTURE2D_DESC* out_desc) {
    if (!frame.picture.texture) return nullptr;
    D3D11_TEXTURE2D_DESC desc{};
    frame.picture.texture->GetDesc(&desc);
    *subresource = frame.picture.subresource;
    *format = desc.Format;
    if (out_desc) *out_desc = desc;
    return frame.picture.texture.Get();
  }

  static bool IsReadableVideoFormat(DXGI_FORMAT format) {
    return format == DXGI_FORMAT_NV12 || format == DXGI_FORMAT_P010 || format == DXGI_FORMAT_AYUV;
  }

  static size_t RowBytesFor(DXGI_FORMAT format, UINT pixels) {
    switch (format) {
      case DXGI_FORMAT_NV12: return size_t{pixels};
      case DXGI_FORMAT_P010: return size_t{pixels} * 2;
      case DXGI_FORMAT_AYUV: return size_t{pixels} * 4;
      default: return 0;
    }
  }

  double LumaOf(const DecodedFrame& frame, const std::optional<ProbeRect>& rect) {
    const uint32_t width = frame.width, height = frame.height;
    if (!rect || width < 2 || height < 2) return NAN;
    ID3D11Device* d3d = decode.device.Get();
    ID3D11DeviceContext* context = decode.context.Get();
    if (!d3d || !context) return NAN;
    UINT subresource = 0;
    DXGI_FORMAT format = DXGI_FORMAT_UNKNOWN;
    D3D11_TEXTURE2D_DESC src_desc{};
    ID3D11Texture2D* source = LumaTexture(frame, &subresource, &format, &src_desc);
    if (!source || !IsReadableVideoFormat(format)) return NAN;
    const uint32_t even_width = std::min(width, src_desc.Width) & ~1u;
    const uint32_t even_height = std::min(height, src_desc.Height) & ~1u;
    if (even_width < 2 || even_height < 2) return NAN;
    if (!luma_staging || luma_width != even_width || luma_height != even_height || luma_format != format) {
      D3D11_TEXTURE2D_DESC desc{};
      desc.Width = even_width;
      desc.Height = even_height;
      desc.MipLevels = 1;
      desc.ArraySize = 1;
      desc.Format = format;
      desc.SampleDesc.Count = 1;
      desc.Usage = D3D11_USAGE_STAGING;
      desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
      luma_staging.Reset();
      if (FAILED(d3d->CreateTexture2D(&desc, nullptr, &luma_staging))) return NAN;
      luma_width = even_width;
      luma_height = even_height;
      luma_format = format;
    }
    const UINT left = static_cast<UINT>(rect->x0 * even_width) & ~1u, upper = static_cast<UINT>(rect->y0 * even_height) & ~1u;
    const UINT right = std::min(even_width, (static_cast<UINT>(std::ceil(rect->x1 * even_width)) + 1) & ~1u);
    const UINT bottom = std::min(even_height, (static_cast<UINT>(std::ceil(rect->y1 * even_height)) + 1) & ~1u);
    if (right <= left || bottom <= upper) return NAN;
    const D3D11_BOX box{left, upper, 0, right, bottom, 1};
    context->CopySubresourceRegion(luma_staging.Get(), 0, left, upper, 0, source, subresource, &box);
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(context->Map(luma_staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return NAN;
    if (mapped.RowPitch < RowBytesFor(format, right)) {
      context->Unmap(luma_staging.Get(), 0);
      return NAN;
    }
    constexpr int kSamples = 16;
    double sum = 0;
    for (int j = 0; j < kSamples; ++j) {
      const UINT y = upper + static_cast<UINT>((bottom - upper) * (j + 0.5) / kSamples);
      const uint8_t* row = static_cast<const uint8_t*>(mapped.pData) + size_t{y} * mapped.RowPitch;
      for (int i = 0; i < kSamples; ++i) {
        const UINT x = left + static_cast<UINT>((right - left) * (i + 0.5) / kSamples);
        if (format == DXGI_FORMAT_NV12) {
          sum += row[x];
        } else if (format == DXGI_FORMAT_P010) {
          uint16_t luma16 = 0;
          std::memcpy(&luma16, row + size_t{x} * 2, sizeof(luma16));
          sum += static_cast<double>(luma16) / 256.0;
        } else {
          // DXGI_FORMAT_AYUV stores [Cr, Cb, Y, Alpha] per pixel in little-endian memory.
          sum += row[size_t{x} * 4 + 2];
        }
      }
    }
    context->Unmap(luma_staging.Get(), 0);
    const double mean = sum / (kSamples * kSamples);
    return frame.colour.full_range ? mean : std::clamp((mean - 16.0) * 255.0 / 219.0, 0.0, 255.0);
  }

  // A decode error: whoever owns the endpoint asks the host for a key frame itself (§7.6) and delivers none but key
  // frames until one arrives, so the presenter only drops what it already queued and makes ingest wait for the next
  // IDR.
  void FailJob(const Job& job) {
    journal.Update(job.seq, [](JournalEntry& entry) { entry.state = EntryState::kFailed; });
    decode_errors.fetch_add(1);
    Report(job.generation, [&](const rdx_frame_reports& r) {
      if (r.decode_failed) r.decode_failed(r.context, job.frame_id);
    });
    failed_generation.store(job.generation);
    std::lock_guard<std::mutex> guard(queue_mutex);
    DropQueuedNonIdr();
  }

  // Under queue_mutex.
  void DropQueuedNonIdr() {
    for (auto it = queue.begin(); it != queue.end();) {
      if (it->kind == Job::kDecode && !it->idr) {
        decode_backlog.Forget(it->ticket);
        RecycleAccessUnitBufferLocked(it->access_unit);
        Skip(it->seq);
        it = queue.erase(it);
      } else {
        ++it;
      }
    }
  }

  void Decoded(DecodedPicture&& picture, const Job& job) {
    DecodedFrame frame;
    frame.picture = std::move(picture);
    frame.colour = job.colour;
    Hand(std::move(frame), job);
  }

  // Reports a decoded frame and hands it to the render thread; `frame` holds the picture and its colour.
  // The decode and render threads share the multithread-protected immediate context, so GPU work submitted
  // by the decoder orders before the render thread's VideoProcessorBlt without stalling the CPU.
  void Hand(DecodedFrame&& frame, const Job& job) {
    const int64_t now = Now();
    std::optional<ProbeRect> rect;
    {
      std::lock_guard<std::mutex> guard(probe_mutex);
      rect = probe;
    }
    frame.seq = job.seq;
    frame.generation = job.generation;
    frame.device_epoch = decode_epoch;
    frame.decoder_epoch = decode_open_epoch + frame.picture.stream_epoch;
    frame.frame_id = job.frame_id;
    frame.width = job.width;
    frame.height = job.height;
    const double luma = LumaOf(frame, rect);
    if (rect) {
      std::lock_guard<std::mutex> guard(probe_mutex);
      samples[next_sample] = SampleSlot{job.generation, job.frame_id, luma, *rect};
      next_sample = (next_sample + 1) % kSampleSlots;
    }
    decoded.fetch_add(1);
    journal.Update(job.seq, [&](JournalEntry& entry) {
      entry.decoded_ms = Ms(now);
      entry.luma = luma;
      entry.state = EntryState::kDecoded;
    });
    sample.Set(job.frame_id, luma, Ms(now));
    const bool is_hidden = hidden.load();
    Report(job.generation, [&](const rdx_frame_reports& r) {
      if (r.decoded) r.decoded(r.context, job.frame_id, now, is_hidden ? 1 : 0, job.width, job.height);
    });
    // The frame it replaces is let go of after the lock: its release returns a texture to the decoder's pool.
    std::optional<DecodedFrame> handed = std::move(frame);
    {
      std::lock_guard<std::mutex> guard(render_mutex);
      std::swap(newest, handed);
    }
    if (handed) Skip(handed->seq);
    SetEvent(wake);
  }

  // True once the decode thread's device no longer works.
  bool DecodeDeviceGone() const { return decode.device && decode.device->GetDeviceRemovedReason() != S_OK; }

  // The presenter matches pictures to frames in submission order and rewrites HEVC IRAP SPS headers to
  // sps_max_num_reorder_pics = 0 (matching H.264); log any remaining non-zero depth if an SPS failed rewrite.
  static void TellHevcReorderDepth(const std::optional<uint32_t>& depth) {
    if (!depth) {
      DebugLine("an HEVC decoder opened; its SPS's sps_max_num_reorder_pics could not be read");
      return;
    }
    DebugLine("an HEVC decoder opened; sps_max_num_reorder_pics %u", static_cast<unsigned>(*depth));
    if (*depth > 0)
      DebugLine("warning: the HEVC stream lets the decoder hold back up to %u pictures for reordering, which delays "
                "each picture's output", static_cast<unsigned>(*depth));
  }

  void DeliverDecodedPictures(std::vector<DecodedPicture>& pictures) {
    // Direct media streams never reorder (no B-frames), so pictures come out in submission order. The decoder's
    // output timestamps are not used to match them: for a stream whose SPS allows reordering it reassigns them.
    for (DecodedPicture& picture : pictures) {
      if (in_decoder.empty()) break;
      Job done = std::move(in_decoder.front());
      in_decoder.pop_front();
      Decoded(std::move(picture), done);
    }
    // The stall clock tracks the oldest handed job still without its picture.
    decode_waiting_since_us.store(in_decoder.empty() ? 0 : in_decoder.front().handed_us);
  }

  void FailInFlight(HRESULT hr, uint64_t for_generation) {
    pictures_.clear();
    decoder_session.Failed();
    decoder_healthy = false;
    for (const Job& waiting : in_decoder) FailJob(waiting);
    in_decoder.clear();
    decode_waiting_since_us.store(0);
    if (IsDeviceLost(hr) || DecodeDeviceGone()) DeviceLost(decode_epoch, for_generation);
  }

  void DrainAsyncOutputs() {
    if (!decoder.IsOpen() || !decoder.IsAsync() || in_decoder.empty()) return;
    pictures_.clear();
    const uint64_t stream_epoch_before = decoder.StreamEpoch();
    const HRESULT hr = decoder.DrainReady(pictures_);
    if (decoder.StreamEpoch() != stream_epoch_before) decoder_epoch.fetch_add(1);
    if (FAILED(hr)) {
      const uint64_t gen = in_decoder.front().generation;
      if (!pictures_.empty()) {
        DeliverDecodedPictures(pictures_);
        pictures_.clear();
      }
      FailInFlight(hr, gen);
      return;
    }
    if (!pictures_.empty()) {
      DeliverDecodedPictures(pictures_);
      pictures_.clear();
    }
    if (!in_decoder.empty()) {
      const HRESULT arm = decoder.ArmAsyncEvent();
      if (FAILED(arm)) {
        const uint64_t gen = in_decoder.front().generation;
        FailInFlight(arm, gen);
      }
    }
  }

  void Decode(Job& job) {
    const auto reopen_decoder = [&]() -> bool {
      for (const Job& waiting : in_decoder) FailJob(waiting);
      in_decoder.clear();
      decode_waiting_since_us.store(0);
      const HRESULT opened = decode.manager ? decoder.Open(decode.manager.Get(), job.codec, job.width, job.height) : E_FAIL;
      ++decode_open_epoch;
      decoder_epoch.fetch_add(1);
      if (FAILED(opened)) {
        decoder_session.Closed();
        decoder_healthy = false;
        RecycleAccessUnitBuffer(job.access_unit);
        FailJob(job);
        if (DecodeDeviceGone()) DeviceLost(decode_epoch, job.generation);
        return false;
      }
      open_codec = job.codec;
      open_profile = job.profile;
      decoder_healthy = true;
      decoder_session.Opened(job.sps, job.pps, job.vps);
      if (job.codec == DecoderCodec::kHevc || job.codec == DecoderCodec::kHevc444) TellHevcReorderDepth(job.reorder_depth);
      return true;
    };

    const bool needs_open = job.idr && (job.codec != open_codec || decoder_session.NeedsOpen(job.sps, job.pps, job.vps));
    const bool try_in_place = needs_open && decoder.IsOpen() && decoder_healthy && job.codec == open_codec &&
                              job.profile == open_profile && job.width > 0 && job.height > 0;
    if (needs_open && !try_in_place) {
      if (!reopen_decoder()) return;
    }
    if (!decoder.IsOpen()) {
      RecycleAccessUnitBuffer(job.access_unit);
      FailJob(job);
      return;
    }
    const int64_t handed = Now();
    job.handed_us = handed;
    if (!decode_waiting_since_us.load()) decode_waiting_since_us.store(handed);
    pictures_.clear();
    uint64_t stream_epoch_before = decoder.StreamEpoch();
    HRESULT hr = decoder.Decode(job.access_unit.data(), job.access_unit.size(), job.seq, pictures_);
    if (decoder.StreamEpoch() != stream_epoch_before) decoder_epoch.fetch_add(1);
    if (FAILED(hr) && try_in_place) {
      if (!pictures_.empty()) {
        DeliverDecodedPictures(pictures_);
        pictures_.clear();
      }
      if (!reopen_decoder()) return;
      const int64_t retry_handed = Now();
      job.handed_us = retry_handed;
      if (!decode_waiting_since_us.load()) decode_waiting_since_us.store(retry_handed);
      stream_epoch_before = decoder.StreamEpoch();
      hr = decoder.Decode(job.access_unit.data(), job.access_unit.size(), job.seq, pictures_);
      if (decoder.StreamEpoch() != stream_epoch_before) decoder_epoch.fetch_add(1);
    }
    RecycleAccessUnitBuffer(job.access_unit);
    if (FAILED(hr)) {
      if (!pictures_.empty()) {
        DeliverDecodedPictures(pictures_);
        pictures_.clear();
      }
      const uint64_t gen = job.generation;
      FailInFlight(hr, gen);
      FailJob(job);
      return;
    }
    if (try_in_place) {
      decoder_session.Opened(job.sps, job.pps, job.vps);
    }
    in_decoder.push_back(std::move(job));
    DeliverDecodedPictures(pictures_);
    pictures_.clear();
  }

  void FlushStaleInDecoder(uint64_t current_generation) {
    if (!in_decoder.empty() && in_decoder.front().generation != current_generation) {
      for (const Job& stale : in_decoder) Skip(stale.seq);
      in_decoder.clear();
      decode_waiting_since_us.store(0);
      decoder_session.Failed();  // a new attempt starts from its own IDR on a fresh decoder
      decoder_healthy = false;
    }
  }

  void DecodeLoop() {
    const HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    for (;;) {
      // Flush stale in-flight entries from prior attempts before draining or applying pipeline_full,
      // so a stalled prior attempt can never deadlock a new attempt's fresh key frame.
      FlushStaleInDecoder(generation.load());
      DrainAsyncOutputs();
      FlushStaleInDecoder(generation.load());
      const bool pipeline_full = decoder.IsAsync() && in_decoder.size() >= kMaxAsyncInFlight;
      Job job;
      bool has_job = false;
      {
        std::lock_guard<std::mutex> lock(queue_mutex);
        if (queue_closing) break;
        const uint64_t current_gen = generation.load();
        const bool stale_in_decoder = !in_decoder.empty() && in_decoder.front().generation != current_gen;
        if (!queue.empty() && (!pipeline_full || stale_in_decoder || queue.front().kind != Job::kDecode ||
                               queue.front().generation != current_gen)) {
          job = std::move(queue.front());
          queue.pop_front();
          if (job.kind == Job::kDecode) decode_backlog.Handed(job.ticket);
          has_job = true;
        }
      }
      if (!has_job) {
        if (!in_decoder.empty() && in_decoder.front().generation != generation.load()) continue;
        HANDLE async_event = (decoder.IsAsync() && !in_decoder.empty()) ? decoder.AsyncEventHandle() : nullptr;
        if (async_event) {
          const HRESULT arm = decoder.ArmAsyncEvent();
          if (FAILED(arm)) {
            FailInFlight(arm, in_decoder.front().generation);
            continue;
          }
          HANDLE handles[2] = {decode_wake, async_event};
          WaitForMultipleObjects(2, handles, FALSE, INFINITE);
        } else {
          WaitForSingleObject(decode_wake, INFINITE);
        }
        continue;
      }
      if (job.generation != generation.load()) {
        if (job.kind == Job::kDecode) RecycleAccessUnitBuffer(job.access_unit);
        Skip(job.seq);
        continue;
      }
      if (job.kind == Job::kKeyRequest) {
        key_requests.fetch_add(1);
        Report(job.generation, [&](const rdx_frame_reports& r) {
          if (r.request_keyframe) r.request_keyframe(r.context, job.frame_id, job.reason);
        });
      } else if (job.kind == Job::kDecodeFailed) {
        FailJob(job);
      } else {
        // Frames that referred to pictures of the device before cannot be decoded on this one: they wait for the
        // key frame ingest asks for.
        if (AdoptDecodeDevice() && !job.idr) {
          Skip(job.seq);
          std::lock_guard<std::mutex> guard(queue_mutex);
          RecycleAccessUnitBufferLocked(job.access_unit);
          DropQueuedNonIdr();
          continue;
        }
        FlushStaleInDecoder(job.generation);
        Decode(job);
      }
    }
    pictures_.clear();
    in_decoder.clear();
    decoder.Close();
    decoder.ClearActivateCache();
    ++decode_open_epoch;
    decoder_epoch.fetch_add(1);
    decoder_healthy = false;
    luma_staging.Reset();
    decode.Reset();
    if (SUCCEEDED(com)) CoUninitialize();
  }

  // ---- Render thread ----
  struct RenderState {
    std::optional<DecodedFrame> drawn;  // the frame on the surface
    std::deque<PendingPresent> presents;
    std::vector<DecodedFrame> retired;  // frames to let go of once no lock is held
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    VideoProcessor processor;
    uint64_t epoch = 0;
    uint64_t seen_decoder_epoch = 0;
    uint64_t frame_decoder_epoch = 0;
    uint32_t surface_width = 0, surface_height = 0;
    uint32_t picture_width = 0, picture_height = 0;
    bool slot = false;    // a frame-latency slot was acquired
    bool redraw = false;  // the surface's geometry changed: draw `drawn` again
    uint64_t generation = 0;
    bool ended = false;              // the attempt failed or stopped: nothing new of it is drawn
    int64_t receiving_since_us = 0;  // the attempt's frames began to arrive; 0 before that and once it ended
    int64_t owner_deadline_us = kRenderWaitNever;
  };

  bool SurfaceHidden() const { return owner ? owner->SurfaceHidden() : display_gone.load(); }
  bool AcceptsFrames(const RenderState& state) const { return !display_gone.load() && !state.ended; }

  void TakeRenderInputs(RenderState& state) {
    bool fresh = false;
    {
      std::lock_guard<std::mutex> guard(render_mutex);
      fresh = new_attempt;
      new_attempt = false;
      state.generation = attempt_generation;
      state.ended = attempt_ended;
      state.receiving_since_us = attempt_ended ? 0 : attempt_receiving_us;
    }
    if (fresh) {
      // The frame stays on the surface; it is only never drawn again.
      if (state.drawn) state.retired.push_back(std::move(*state.drawn));
      state.drawn.reset();
      state.presents.clear();
      state.processor.ClearInputViews();
    }
  }

  void AdoptRenderDevice(RenderState& state) {
    ComPtr<ID3D11Device> current;
    {
      std::lock_guard<std::mutex> guard(device_mutex);
      if (device_epoch == state.epoch) return;
      current = device;
      state.epoch = device_epoch;
    }
    if (state.drawn) state.retired.push_back(std::move(*state.drawn));
    state.drawn.reset();
    state.presents.clear();
    state.processor.Close();
    state.device = current;
    state.context.Reset();
    state.surface_width = state.surface_height = 0;
    state.picture_width = state.picture_height = 0;
    // The new device has a fresh swap chain whose waitable latency object must be waited on before
    // its first Present so SetMaximumFrameLatency(1) stays in effect.
    state.slot = false;
    if (current) {
      current->GetImmediateContext(&state.context);
      // A failure shows as a failed conversion.
      state.processor.Open(current.Get(), state.context.Get());
    }
  }

  uint64_t DeviceEpoch() {
    std::lock_guard<std::mutex> guard(device_mutex);
    return device_epoch;
  }

  StallClock StallClockOf(const RenderState& state) const {
    return StallClock{decode_waiting_since_us.load(), state.receiving_since_us,
                      stall_reported_generation.load() == state.generation};
  }

  void CheckStall(const RenderState& state) {
    if (StallDue(StallClockOf(state), Now())) ReportStall(state.generation);
  }

  // Under draw_mutex. Converts `frame` into the surface's next buffer (running D3D11 EASU+RCAS
  // sharp upscaling when the window scales the picture >= 1.15x) and hands it to the display.
  int32_t DrawFrame(RenderState& state, const DecodedFrame& frame, uint32_t* present_id) {
    uint32_t target_w = frame.width;
    uint32_t target_h = frame.height;
    if (window_hooks.target_size && window_hooks.set_scale_matrix) {
      window_hooks.target_size(display.context, frame.width, frame.height, &target_w, &target_h);
    }
    if (target_w != state.surface_width || target_h != state.surface_height ||
        frame.width != state.picture_width || frame.height != state.picture_height) {
      // Swap-chain ResizeBuffers fails if any VideoProcessorOutputView or RTV still references a back buffer.
      state.processor.ClearOutputViews();
      int32_t resized = display.resize(display.context, target_w, target_h);
      if (resized != RDX_PRESENTER_WINDOWS_OK) return resized;
      if (window_hooks.set_scale_matrix) {
        if (!window_hooks.set_scale_matrix(display.context, frame.width, frame.height, target_w, target_h) &&
            (target_w != frame.width || target_h != frame.height)) {
          // If the swap-chain scale matrix was refused, fall back to native picture size.
          target_w = frame.width;
          target_h = frame.height;
          resized = display.resize(display.context, target_w, target_h);
          if (resized != RDX_PRESENTER_WINDOWS_OK) return resized;
          window_hooks.set_scale_matrix(display.context, frame.width, frame.height, target_w, target_h);
        }
      }
      state.surface_width = target_w;
      state.surface_height = target_h;
      state.picture_width = frame.width;
      state.picture_height = frame.height;
    }
    ComPtr<ID3D11Texture2D> buffer;
    buffer.Attach(static_cast<ID3D11Texture2D*>(display.back_buffer(display.context)));
    if (!buffer) return RDX_PRESENTER_WINDOWS_INTERNAL;
    const HRESULT hr = Convert(state, frame, buffer.Get());
    buffer.Reset();
    if (FAILED(hr)) {
      state.processor.ClearOutputViews();
      const bool gone = IsDeviceLost(hr) || (state.device && state.device->GetDeviceRemovedReason() != S_OK);
      return gone ? RDX_PRESENTER_WINDOWS_DEVICE_LOST : RDX_PRESENTER_WINDOWS_INTERNAL;
    }
    const int32_t presented_status = display.present(display.context, present_id);
    if (presented_status != RDX_PRESENTER_WINDOWS_OK) state.processor.ClearOutputViews();
    return presented_status;
  }

  static HRESULT Convert(RenderState& state, const DecodedFrame& frame, ID3D11Texture2D* buffer) {
    if (frame.decoder_epoch != state.frame_decoder_epoch) {
      state.processor.ClearInputViews();
      state.frame_decoder_epoch = frame.decoder_epoch;
    }
    return state.processor.Convert(frame.picture, frame.width, frame.height, frame.colour, buffer);
  }

  // Under draw_mutex.
  void Draw(RenderState& state) {
    if (!state.slot || SurfaceHidden() || lost_epoch.load() == state.epoch) return;
    std::optional<DecodedFrame> next;
    if (AcceptsFrames(state)) {
      std::lock_guard<std::mutex> guard(render_mutex);
      next = std::move(newest);
      newest.reset();
    }
    if (next && (next->generation != state.generation || next->device_epoch != state.epoch)) {
      state.retired.push_back(std::move(*next));
      next.reset();
    }
    const DecodedFrame* frame = next ? &*next : state.redraw && state.drawn ? &*state.drawn : nullptr;
    if (!frame) return;
    uint32_t present_id = 0;
    const int32_t status = DrawFrame(state, *frame, &present_id);
    state.slot = false;
    state.redraw = false;
    if (status != RDX_PRESENTER_WINDOWS_OK) {
      // A lost device or a broken surface cannot show the picture: fail the attempt as a decoder stall does.
      if (next) {
        Skip(next->seq);
        state.retired.push_back(std::move(*next));
      }
      if (status == RDX_PRESENTER_WINDOWS_DEVICE_LOST) DeviceLost(state.epoch, state.generation);
      else ReportStall(state.generation);
      return;
    }
    if (next) {
      state.presents.push_back(PendingPresent{present_id, next->seq, next->generation, next->frame_id, Now()});
      if (state.drawn) state.retired.push_back(std::move(*state.drawn));
      state.drawn = std::move(next);
    }
    shown.store(!display_gone.load());
    if (owner) owner->FrameDrawn();
  }

  // Under draw_mutex.
  void MatchPresents(RenderState& state) {
    if (state.presents.empty()) return;
    uint32_t id = 0;
    int64_t glass_us = 0;
    const bool known = display.presented(display.context, &id, &glass_us) != 0;
    const int64_t now = Now();
    while (!state.presents.empty()) {
      const PendingPresent& pending = state.presents.front();
      if (known && pending.id == id) {
        presented.fetch_add(1);
        journal.Update(pending.seq, [&](JournalEntry& entry) {
          entry.presented_ms = entry.glass_ms = Ms(glass_us);
          entry.state = EntryState::kPresented;
        });
        // The display gives a vertical-blank time, so the presented time is the glass time (§11.6).
        Report(pending.generation, [&](const rdx_frame_reports& r) {
          if (r.presented) r.presented(r.context, pending.frame_id, glass_us, glass_us);
        });
      } else if ((known && pending.id < id) || now - pending.at_us > kPresentMatchWindowUs) {
        journal.Update(pending.seq, [](JournalEntry& entry) { entry.state = EntryState::kNotPresented; });
      } else {
        break;
      }
      state.presents.pop_front();
    }
  }

  // Under draw_mutex. The frame on the surface, for the grab that waits; with none drawn yet, the grab waits on.
  void ServeGrab(RenderState& state) {
    if (!state.drawn || !state.device || !state.context) return;
    if (const uint64_t ticket = grab.Claim()) grab.Answer(ticket, CopyDrawn(state, *state.drawn));
  }

  // A staging texture of `format` that `width` x `height` of a texture's subresource can be copied into.
  static ComPtr<ID3D11Texture2D> Staging(RenderState& state, DXGI_FORMAT format, uint32_t width, uint32_t height) {
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = format;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ComPtr<ID3D11Texture2D> staging;
    if (FAILED(state.device->CreateTexture2D(&desc, nullptr, &staging))) return nullptr;
    return staging;
  }

  // Under draw_mutex. Reads Media Foundation's decoded picture (NV12, P010 or AYUV) through a staging copy into 8-bit
  // NV12 planes: `y` gets `width` x `height` bytes and `uv` the interleaved [Cb, Cr] chroma rows below them.
  static bool ReadNv12(RenderState& state, const DecodedFrame& frame, uint32_t width, uint32_t height, uint8_t* y, uint8_t* uv) {
    if (!frame.picture.texture) return false;
    D3D11_TEXTURE2D_DESC src_desc{};
    frame.picture.texture->GetDesc(&src_desc);
    const DXGI_FORMAT format = src_desc.Format;
    if (!IsReadableVideoFormat(format) || src_desc.Width < width || src_desc.Height < height) return false;
    ComPtr<ID3D11Texture2D> staging = Staging(state, format, width, height);
    if (!staging) return false;
    const D3D11_BOX box{0, 0, 0, width, height, 1};
    state.context->CopySubresourceRegion(staging.Get(), 0, 0, 0, 0, frame.picture.texture.Get(), frame.picture.subresource, &box);
    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(state.context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return false;
    const bool fits = mapped.RowPitch >= RowBytesFor(format, width);
    const uint8_t* source = static_cast<const uint8_t*>(mapped.pData);
    if (fits) {
      if (format == DXGI_FORMAT_NV12) {
        for (size_t row = 0; row < height; ++row) std::memcpy(y + row * width, source + row * mapped.RowPitch, width);
        // A mapped NV12 texture's chroma rows follow its luma rows, at the same pitch.
        for (size_t row = 0; row < height / 2; ++row)
          std::memcpy(uv + row * width, source + (height + row) * mapped.RowPitch, width);
      } else if (format == DXGI_FORMAT_P010) {
        // P010 stores 10-bit samples MSB-aligned in 16-bit words; high byte is the 8-bit luma/chroma value.
        for (size_t row = 0; row < height; ++row) {
          const uint8_t* src_row = source + row * mapped.RowPitch;
          uint8_t* dst_row = y + row * width;
          for (size_t col = 0; col < width; ++col) {
            uint16_t sample = 0;
            std::memcpy(&sample, src_row + col * 2, sizeof(sample));
            dst_row[col] = static_cast<uint8_t>(sample >> 8);
          }
        }
        for (size_t row = 0; row < height / 2; ++row) {
          const uint8_t* src_row = source + (height + row) * mapped.RowPitch;
          uint8_t* dst_row = uv + row * width;
          for (size_t col = 0; col < width; ++col) {
            uint16_t sample = 0;
            std::memcpy(&sample, src_row + col * 2, sizeof(sample));
            dst_row[col] = static_cast<uint8_t>(sample >> 8);
          }
        }
      } else {
        // DXGI_FORMAT_AYUV stores [Cr, Cb, Y, Alpha] per pixel; extract Y and 2x2-average [Cb, Cr] into NV12 UV.
        for (size_t row = 0; row < height; ++row) {
          const uint8_t* src_row = source + row * mapped.RowPitch;
          uint8_t* dst_row = y + row * width;
          for (size_t col = 0; col < width; ++col) dst_row[col] = src_row[col * 4 + 2];
        }
        for (size_t row = 0; row < height / 2; ++row) {
          const uint8_t* top = source + (row * 2) * mapped.RowPitch;
          const uint8_t* bot = source + (row * 2 + 1) * mapped.RowPitch;
          uint8_t* dst_row = uv + row * width;
          for (size_t col = 0; col < width; col += 2) {
            const size_t x0 = col * 4, x1 = (col + 1) * 4;
            const unsigned cb = unsigned{top[x0 + 1]} + top[x1 + 1] + bot[x0 + 1] + bot[x1 + 1];
            const unsigned cr = unsigned{top[x0 + 0]} + top[x1 + 0] + bot[x0 + 0] + bot[x1 + 0];
            dst_row[col] = static_cast<uint8_t>((cb + 2u) >> 2);
            dst_row[col + 1] = static_cast<uint8_t>((cr + 2u) >> 2);
          }
        }
      }
    }
    state.context->Unmap(staging.Get(), 0);
    return fits;
  }

  // Under draw_mutex. The frame as NV12 in one block from std::malloc that rdx_presenter_windows_grab_free frees. Null
  // when it cannot be read.
  rdx_presenter_windows_grab* CopyDrawn(RenderState& state, const DecodedFrame& frame) {
    // 4:2:0 crops in steps of two, so a picture's sides are even; NV12 textures must be.
    const uint32_t width = frame.width & ~1u, height = frame.height & ~1u;
    if (width < 2 || height < 2) return nullptr;
    const size_t luma_bytes = size_t{width} * height, chroma_rows = height / 2;
    void* block = std::malloc(sizeof(rdx_presenter_windows_grab) + luma_bytes + width * chroma_rows);
    rdx_presenter_windows_grab* grabbed = static_cast<rdx_presenter_windows_grab*>(block);
    if (!grabbed) return nullptr;
    uint8_t* y = static_cast<uint8_t*>(block) + sizeof(rdx_presenter_windows_grab);
    uint8_t* uv = y + luma_bytes;
    const bool read = ReadNv12(state, frame, width, height, y, uv);
    if (!read) {
      std::free(block);
      return nullptr;
    }
    *grabbed = {};
    grabbed->struct_size = sizeof(*grabbed);
    grabbed->frame_id = frame.frame_id;
    grabbed->width = width;
    grabbed->height = height;
    grabbed->y = y;
    grabbed->uv = uv;
    grabbed->y_stride = grabbed->uv_stride = width;
    grabbed->matrix = frame.colour.bt709 ? RDX_PRESENTER_WINDOWS_MATRIX_BT709 : RDX_PRESENTER_WINDOWS_MATRIX_BT601;
    grabbed->full_range = frame.colour.full_range ? 1 : 0;
    return grabbed;
  }

  uint32_t WaitTimeout(const RenderState& state, bool wait_by_event) {
    return RenderWaitMs(state.owner_deadline_us, StallClockOf(state), !state.presents.empty(), Now(),
                        display_refresh_hz.load(std::memory_order_relaxed), wait_by_event);
  }

  // Waits for the next thing to do: a wake, a deadline, or the swapchain's frame-latency waitable
  // object (both when a frame is ready to draw and when a previously presented frame is pending
  // scanout statistics, replacing 500 Hz polling with event-driven vblank/flip synchronization).
  void WaitForWork(RenderState& state) {
    bool wants_slot = false;
    const bool can_wait_surface = !state.slot && !SurfaceHidden() && lost_epoch.load() != state.epoch;
    if (can_wait_surface) {
      std::lock_guard<std::mutex> guard(render_mutex);
      wants_slot = (newest && AcceptsFrames(state)) || (state.redraw && state.drawn);
    }
    const bool wait_present_event =
        can_wait_surface && !wants_slot && !state.presents.empty() && window_hooks.wait_frame_or_wake != nullptr;
    const uint32_t timeout = WaitTimeout(state, wait_present_event);
    if (!wants_slot && !wait_present_event) {
      WaitForSingleObject(wake, timeout);
      return;
    }
    if (window_hooks.wait_frame_or_wake) {
      const int32_t waited_result = window_hooks.wait_frame_or_wake(display.context, wake, timeout);
      if (waited_result == 1) {
        state.slot = true;
        WaitForSingleObject(wake, 0);  // the pass that follows serves a wake that is pending
      } else if (waited_result < 0) {
        // A surface without a waitable handle must not turn this into a spin, and pending
        // present statistics need the vblank-paced poll timeout rather than the 1 s event timeout.
        WaitForSingleObject(wake, wait_present_event ? WaitTimeout(state, false) : timeout);
      }
      return;
    }
    const uint32_t turn = std::min(timeout, kSlotTurnMs);
    const ULONGLONG began = GetTickCount64();
    if (display.wait_frame(display.context, turn)) {
      state.slot = true;
      WaitForSingleObject(wake, 0);  // the pass that follows serves a wake that is pending
      return;
    }
    // A surface that answers at once that it takes no frame must not turn this into a spin.
    const ULONGLONG waited = GetTickCount64() - began;
    WaitForSingleObject(wake, waited < turn ? static_cast<DWORD>(turn - waited) : 0);
  }

  void RenderLoop() {
    RenderState state;
    for (;;) {
      WaitForWork(state);
      if (closing.load()) break;
      TakeRenderInputs(state);
      if (owner && owner->PassBegins(state.generation, Now())) state.redraw = true;
      CheckStall(state);
      AdoptRenderDevice(state);
      const uint64_t current_decoder = decoder_epoch.load();
      if (current_decoder != state.seen_decoder_epoch) {
        state.processor.ClearInputViews();
        state.seen_decoder_epoch = current_decoder;
      }
      if (display_gone.load()) {
        state.processor.ClearInputViews();
        state.processor.ClearOutputViews();
      }
      {
        std::lock_guard<std::mutex> guard(draw_mutex);
        // The device was replaced since this pass took it: the next pass draws on the new one.
        if (DeviceEpoch() == state.epoch) {
          Draw(state);
          MatchPresents(state);
          // One flag read while nobody asks.
          if (grab.IsWanted()) ServeGrab(state);
        } else {
          SetEvent(wake);
        }
      }
      state.retired.clear();
      state.owner_deadline_us = owner ? owner->PassEnds(Now()) : kRenderWaitNever;
    }
    shown.store(false);
    state.drawn.reset();
    state.retired.clear();
    state.processor.Close();
    state.context.Reset();
    state.device.Reset();
    if (owner) owner->RenderEnds();
    bool release_now = false;
    {
      std::lock_guard<std::mutex> guard(exit_mutex);
      render_done = true;
      if (release_wanted && !released) released = release_now = true;
    }
    if (release_now && display.release) display.release(display.context);
  }
};

PresenterCore::PresenterCore(std::shared_ptr<State> state) : state_(std::move(state)) {}

std::unique_ptr<PresenterCore> PresenterCore::Create(const rdx_presenter_windows_display& display, int64_t (*now_us)(),
                                                     const CoreEvents& events, SurfaceOwner* owner, int32_t* status) {
  const auto fail = [&](int32_t code) {
    *status = code;
    if (display.release) display.release(display.context);
    return nullptr;
  };
  if (!now_us || !display.device || !display.resize || !display.back_buffer || !display.present || !display.presented ||
      !display.wait_frame)
    return fail(RDX_PRESENTER_WINDOWS_INVALID_ARGUMENT);
  auto state = std::make_shared<State>();
  state->display = display;
  state->window_hooks = WindowHooksFor(display);
  state->clock = now_us;
  state->events = events;
  state->owner = owner;
  state->wake = CreateEventW(nullptr, FALSE, FALSE, nullptr);
  state->decode_wake = CreateEventW(nullptr, FALSE, FALSE, nullptr);
  if (!state->wake || !state->decode_wake) return fail(RDX_PRESENTER_WINDOWS_INTERNAL);
  state->device.Attach(static_cast<ID3D11Device*>(display.device(display.context)));
  ComPtr<ID3D11VideoDevice> video;
  // Without video support there is no hardware decoder and no conversion on this device.
  if (!state->device || FAILED(state->device.As(&video))) return fail(RDX_PRESENTER_WINDOWS_UNAVAILABLE);
  state->device_epoch = 1;
  state->decode_thread = std::thread([state] {
    SetThreadDescription(GetCurrentThread(), L"rdx-presenter-decode");
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    state->DecodeLoop();
  });
  state->render_thread = std::thread([state] {
    SetThreadDescription(GetCurrentThread(), L"rdx-presenter-render");
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    state->RenderLoop();
  });
  *status = RDX_PRESENTER_WINDOWS_OK;
  return std::unique_ptr<PresenterCore>(new PresenterCore(std::move(state)));
}

PresenterCore::~PresenterCore() {
  Close();
  State& state = *state_;
  bool release_now = false;
  {
    std::lock_guard<std::mutex> guard(state.exit_mutex);
    state.release_wanted = true;
    if (state.render_done && !state.released) state.released = release_now = true;
  }
  if (release_now && state.display.release) state.display.release(state.display.context);
}

void PresenterCore::Attached(const rdx_frame_reports& reports) {
  {
    std::lock_guard<std::mutex> guard(state_->report_mutex);
    state_->reports = reports;
    state_->attached = true;
    state_->reported_refresh_hz = 0;
  }
  state_->ReportRefreshHz();
}

uint64_t PresenterCore::AttemptBegan(bool receiving) {
  State& state = *state_;
  uint64_t attempt = 0;
  {
    // A report of the attempt before that is running is waited for here; none of it starts afterwards.
    std::lock_guard<std::mutex> guard(state.report_mutex);
    attempt = state.generation.fetch_add(1) + 1;
    state.reporting = state.events_open;
  }
  {
    std::lock_guard<std::mutex> guard(state.queue_mutex);
    state.decode_backlog.Dropped();  // the last attempt's queued jobs are stale and no longer wait
  }
  state.sets = {};
  state.hevc_sets = {};
  state.tracker.Reset();
  state.waiting_for_key = true;
  state.key_requested = false;
  state.active_sps.clear();
  state.active_pps.clear();
  state.active_vps.clear();
  state.active_av1.clear();
  state.last_width = state.last_height = 0;
  state.presenting_us.store(0);
  state.fault_onset_us.store(0);
  std::optional<DecodedFrame> stale;
  {
    std::lock_guard<std::mutex> guard(state.render_mutex);
    state.new_attempt = true;
    state.attempt_generation = attempt;
    state.attempt_ended = false;
    state.attempt_receiving_us = receiving ? state.Now() : 0;
    std::swap(stale, state.newest);
  }
  if (state.decode_wake) SetEvent(state.decode_wake);
  SetEvent(state.wake);
  return attempt;
}

void PresenterCore::AttemptReceiving() {
  State& state = *state_;
  {
    std::lock_guard<std::mutex> guard(state.render_mutex);
    if (state.attempt_ended || state.attempt_receiving_us) return;
    state.attempt_receiving_us = state.Now();
  }
  SetEvent(state.wake);
}

void PresenterCore::AttemptPresenting() {
  int64_t unset = 0;
  state_->presenting_us.compare_exchange_strong(unset, state_->Now());
}

void PresenterCore::AttemptEnded() {
  State& state = *state_;
  {
    std::lock_guard<std::mutex> guard(state.render_mutex);
    state.attempt_ended = true;
  }
  SetEvent(state.wake);
}

void PresenterCore::Frame(const rdx_frame& frame) { state_->OnFrame(frame); }

uint64_t PresenterCore::Attempt() const { return state_->generation.load(); }

void PresenterCore::ReportsEnd() {
  std::lock_guard<std::mutex> guard(state_->report_mutex);
  state_->reporting = false;
}

int64_t PresenterCore::NowUs() const { return state_->Now(); }

void PresenterCore::SetHidden(bool hidden) { state_->hidden.store(hidden); }

void PresenterCore::Wake() { SetEvent(state_->wake); }

void PresenterCore::SetProbeRect(const std::optional<ProbeRect>& probe) {
  std::lock_guard<std::mutex> guard(state_->probe_mutex);
  state_->probe = probe;
}

int32_t PresenterCore::SampleFrame(uint32_t frame_id, const ProbeRect& rect, double* luma) {
  State& state = *state_;
  if (!luma || !(rect.x0 >= 0 && rect.y0 >= 0 && rect.x1 <= 1 && rect.y1 <= 1 && rect.x0 < rect.x1 && rect.y0 < rect.y1)) return 1;
  const uint64_t attempt = state.generation.load();
  std::lock_guard<std::mutex> guard(state.probe_mutex);
  if (!state.probe || !(*state.probe == rect)) {
    state.probe = rect;
    return 1;
  }
  for (const SampleSlot& slot : state.samples) {
    if (slot.generation != attempt || slot.frame_id != frame_id || !(slot.rect == rect) || !std::isfinite(slot.luma)) continue;
    *luma = slot.luma;
    return 0;
  }
  return 1;
}

std::optional<Sample> PresenterCore::LatestSample() { return state_->sample.Get(); }

std::vector<JournalEntry> PresenterCore::TakeJournal() { return state_->journal.Take(Ms(state_->Now())); }

int32_t PresenterCore::GrabShown(uint32_t timeout_ms, rdx_presenter_windows_grab** out_grab) {
  State& state = *state_;
  void* picture = nullptr;
  switch (state.grab.Ask(timeout_ms, &picture, [&] { SetEvent(state.wake); })) {
    case rdx_present::GrabSlot::Outcome::kAnswered:
      *out_grab = static_cast<rdx_presenter_windows_grab*>(picture);
      return RDX_PRESENTER_WINDOWS_OK;
    case rdx_present::GrabSlot::Outcome::kTimedOut: return RDX_PRESENTER_WINDOWS_UNAVAILABLE;
    case rdx_present::GrabSlot::Outcome::kFailed: return RDX_PRESENTER_WINDOWS_INTERNAL;
    case rdx_present::GrabSlot::Outcome::kBusy:
    case rdx_present::GrabSlot::Outcome::kClosed: break;
  }
  return RDX_PRESENTER_WINDOWS_INVALID_STATE;
}

uint32_t PresenterCore::HardwareCodecs() const {
  State& state = *state_;
  ComPtr<ID3D11Device> device;
  uint64_t epoch = 0;
  {
    std::lock_guard<std::mutex> guard(state.device_mutex);
    device = state.device;
    epoch = state.device_epoch;
  }
  std::lock_guard<std::mutex> guard(state.codecs_mutex);
  // The probe opens a decoder, so it runs once for each device.
  if (state.codecs_epoch != epoch) {
    state.decodes_hevc = DecodesInHardware(device.Get(), DecoderCodec::kHevc);
    state.decodes_av1 = DecodesInHardware(device.Get(), DecoderCodec::kAv1);
    state.decodes_hevc_444 = DecodesInHardware(device.Get(), DecoderCodec::kHevc444);
    state.codecs_epoch = epoch;
  }
  return RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_H264) | (state.decodes_hevc ? RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_HEVC) : 0u) |
         (state.decodes_av1 ? RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_AV1) : 0u) |
         (state.decodes_hevc_444 ? RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_HEVC_444) : 0u);
}

CoreStats PresenterCore::Stats() const {
  const State& state = *state_;
  CoreStats out;
  out.shown = state.shown.load();
  out.decoded = state.decoded.load();
  out.presented = state.presented.load();
  out.decode_errors = state.decode_errors.load();
  out.key_requests = state.key_requests.load();
  out.fault_onset_us = state.fault_onset_us.load();
  return out;
}

bool PresenterCore::SetDecodeErrorFault([[maybe_unused]] uint32_t after_ms) {
#ifdef RDX_PRESENTER_DEVELOPMENT
  state_->fault_after_ms.store(after_ms);
  state_->fault_set.store(true);
  return true;
#else
  return false;
#endif
}

void PresenterCore::DisplayChanged() {
  State& state = *state_;
  if (state.closed) return;
  state.ReportRefreshHz();
  // Let go of after the locks; the decode and render threads drop their own references as they notice the epoch.
  ComPtr<ID3D11Device> replaced;
  {
    std::lock_guard<std::mutex> drawing(state.draw_mutex);
    ComPtr<ID3D11Device> answered;
    answered.Attach(static_cast<ID3D11Device*>(state.display.device(state.display.context)));
    std::lock_guard<std::mutex> guard(state.device_mutex);
    if (answered.Get() == state.device.Get()) return;
    replaced.Swap(state.device);
    state.device.Swap(answered);
    ++state.device_epoch;
    // A display without a device has nothing to draw on, and nothing more to tell about that.
    if (!state.device) state.lost_epoch.store(state.device_epoch);
  }
  state.needs_key.store(true);
  SetEvent(state.wake);
}

void PresenterCore::DisplayLost() {
  State& state = *state_;
  state.display_gone.store(true);
  state.hidden.store(true);
  state.shown.store(false);
  SetEvent(state.wake);
}

void PresenterCore::Close() {
  State& state = *state_;
  if (state.closed) return;
  state.closed = true;
  state.closing.store(true);
  state.grab.Close();
  {
    // A report or an event that is running is waited for here; none starts afterwards.
    std::lock_guard<std::mutex> guard(state.report_mutex);
    state.reporting = false;
    state.events_open = false;
  }
  {
    std::lock_guard<std::mutex> guard(state.queue_mutex);
    state.queue_closing = true;
    state.access_unit_pool.clear();
  }
  if (state.decode_wake) SetEvent(state.decode_wake);
  SetEvent(state.wake);
  JoinBounded(state.render_thread);
  JoinBounded(state.decode_thread);
}

}  // namespace rdx_windows
