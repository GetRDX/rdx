// The presenter library's Direct media presenter and its C interface (rdx_presenter.h; docs/direct.md §9, §11.6;
// docs/native-presenter.md). Frames arrive on their source's thread, are parsed there, decoded on a dedicated queue and
// presented without touching the main thread. The presenter owns no endpoint: it reports through the owner's five
// callbacks, stamps with the owner's clock and reaches the screen through the display interface, so this file holds
// no AppKit and no UIKit. Frame bytes are untrusted: every structure is parsed by the bounds-checked code in
// h264-parse.h.
#import "video.h"

#include <TargetConditionals.h>
#include <os/lock.h>

#include <atomic>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <shared_mutex>

#include "direct-media-backlog.h"
#include "grab-slot.h"
#include "rdx_presenter.h"

namespace {

using rdx_present::EntryState;
using rdx_present::Journal;
using rdx_present::kMaxFrameBytes;
using rdx_present::kMaxSubmitsPerSecond;
using rdx_present::Layout;
using rdx_present::LumaOf;
using rdx_present::ProbeRect;
using rdx_present::UsToMs;

constexpr int64_t kStallCheckUs = 100000;
// How far the owner's clock may be from the mach host clock, which stamps presentedTime and the display's refreshes.
constexpr int64_t kMaxClockDifferenceUs = 1000000;

static_assert(rdx_present::kJournalSize == RDX_PRESENTER_JOURNAL_ENTRIES, "one take holds the whole journal");
static_assert(rdx_present::kCodecH264 == RDX_PRESENTER_CODEC_H264 && rdx_present::kCodecHevc == RDX_PRESENTER_CODEC_HEVC &&
                  rdx_present::kCodecAv1 == RDX_PRESENTER_CODEC_AV1,
              "the codec numbers are the header's");
static_assert(static_cast<uint32_t>(rdx_present::Filter::kAuto) == RDX_PRESENTER_FILTER_AUTO &&
                  static_cast<uint32_t>(rdx_present::Filter::kBilinear) == RDX_PRESENTER_FILTER_BILINEAR &&
                  static_cast<uint32_t>(rdx_present::Filter::kSharp) == RDX_PRESENTER_FILTER_SHARP,
              "the filter numbers are the header's");

// A Direct media frame's timeline (docs/direct.md §11.2, §13.5 DmJournalEntry), the owner's clock in ms.
struct DmEntry {
  uint64_t seq = 0;
  uint32_t frame_id = 0;
  bool key = false;
  uint32_t bytes = 0, width = 0, height = 0;
  double capture = NAN, encoded = NAN, sent_first = NAN, sent_last = NAN;
  double recv_first = NAN, recv_last = NAN, complete = NAN, clock_error = NAN;
  double submitted = NAN, decoded = NAN, presented = NAN, glass = NAN, luma = NAN;
  // The present path, for a frame that was rendered: its render block started, nextDrawable returned, the command
  // buffer completed.
  double render = NAN, drawable = NAN, gpu_done = NAN;
  EntryState state = EntryState::kSubmitted;
};

// Reports to the owner, for the current attempt only. Other threads report only through With, which holds a shared
// lock across the call; Close and Open take it exclusively, so when they return no report of an earlier attempt is
// running and none starts. The owner never waits for the main thread inside a report, and the thread frames arrive on
// never takes this lock, so whatever the owner joins after Close cannot wait on it.
class ReportGate {
 public:
  template <typename Call>
  void With(uint64_t attempt, Call&& call) {
    std::shared_lock<std::shared_mutex> lock(mutex_);
    if (open_ && attempt == attempt_.load()) call();
  }
  // Runs `call(reporting)` under the shared lock while `attempt` is still current and the gate is not shut,
  // so beginAttempt (Open) and close (Shut) wait before clearing per-attempt state.
  template <typename Call>
  bool WhileAttempt(uint64_t attempt, Call&& call) {
    std::shared_lock<std::shared_mutex> lock(mutex_);
    if (shut_ || attempt != attempt_.load()) return false;
    call(open_);
    return true;
  }
  uint64_t attempt() const { return attempt_.load(); }
  void Close() {
    std::unique_lock<std::shared_mutex> lock(mutex_);
    open_ = false;
  }
  // For good: no attempt opens it again.
  void Shut() {
    std::unique_lock<std::shared_mutex> lock(mutex_);
    open_ = false;
    shut_ = true;
  }
  // The next attempt, before its source can deliver anything; 0 once shut.
  uint64_t Open() {
    std::unique_lock<std::shared_mutex> lock(mutex_);
    if (shut_) return 0;
    open_ = true;
    return attempt_.fetch_add(1) + 1;
  }

 private:
  std::shared_mutex mutex_;
  bool open_ = false, shut_ = false;
  std::atomic<uint64_t> attempt_{0};
};

struct DirectDecodeJob {
  uint64_t attempt = 0;
  uint64_t ticket = 0;  // in the decode backlog
  DmEntry entry;
  rdx_present::DirectJob job;
};

struct DirectSample {
  bool set = false;
  uint32_t frame_id = 0;
  double luma = NAN;
  int64_t decoded_us = 0;
};

struct DirectCounters {
  std::atomic<uint64_t> decoded{0}, presented{0}, decode_errors{0}, key_requests{0};
};

// One decoded frame waiting in _presentQueue; owns a retained CVPixelBufferRef.
struct PendingFrame {
  CVPixelBufferRef buffer = nullptr;
  uint64_t attempt = 0;
  uint64_t seq = 0;
  uint32_t frame_id = 0;
};

void ReleasePendingBuffers(std::vector<PendingFrame>& items) {
  for (const PendingFrame& item : items) {
    if (item.buffer) CVPixelBufferRelease(item.buffer);
  }
  items.clear();
}

bool SameRect(const ProbeRect& a, const ProbeRect& b) {
  return a.set == b.set && a.x0 == b.x0 && a.y0 == b.y0 && a.x1 == b.x1 && a.y1 == b.y1;
}

uint32_t MatrixNumber(rdx_present::YcbcrMatrix matrix) {
  switch (matrix) {
    case rdx_present::YcbcrMatrix::kBt709: return RDX_PRESENTER_MATRIX_BT709;
    case rdx_present::YcbcrMatrix::kBt2020: return RDX_PRESENTER_MATRIX_BT2020;
    case rdx_present::YcbcrMatrix::kSmpte240: return RDX_PRESENTER_MATRIX_SMPTE240;
    case rdx_present::YcbcrMatrix::kBt601: break;
  }
  return RDX_PRESENTER_MATRIX_BT601;
}

// The grab's copy of a decoded frame: the struct and both planes, rows packed, in one block from std::malloc, which
// rdx_presenter_grab_free frees. Null when the frame cannot be read.
rdx_presenter_grab* GrabOf(CVImageBufferRef image, uint32_t frame_id) {
  rdx_presenter_grab* grab = nullptr;
  rdx_present::ReadNv12(image, [&](const rdx_present::Nv12Planes& planes) {
    const size_t uv_row = (planes.width + 1) / 2 * 2, uv_rows = (planes.height + 1) / 2;
    if (planes.width > UINT32_MAX || planes.height > UINT32_MAX) return;
    const size_t luma_bytes = planes.width * planes.height;
    void* block = std::malloc(sizeof(rdx_presenter_grab) + luma_bytes + uv_row * uv_rows);
    if (!block) return;
    grab = static_cast<rdx_presenter_grab*>(block);
    uint8_t* y = static_cast<uint8_t*>(block) + sizeof(rdx_presenter_grab);
    uint8_t* uv = y + luma_bytes;
    for (size_t row = 0; row < planes.height; ++row)
      std::memcpy(y + row * planes.width, planes.y + row * planes.y_stride, planes.width);
    for (size_t row = 0; row < uv_rows; ++row) std::memcpy(uv + row * uv_row, planes.uv + row * planes.uv_stride, uv_row);
    *grab = {};
    grab->struct_size = sizeof(*grab);
    grab->frame_id = frame_id;
    grab->width = static_cast<uint32_t>(planes.width);
    grab->height = static_cast<uint32_t>(planes.height);
    grab->y = y;
    grab->uv = uv;
    grab->y_stride = static_cast<uint32_t>(planes.width);
    grab->uv_stride = static_cast<uint32_t>(uv_row);
    grab->matrix = MatrixNumber(planes.matrix);
    grab->full_range = planes.full_range ? 1 : 0;
  });
  return grab;
}

}  // namespace

@interface RDXDirectPresenter : NSObject
- (instancetype)initWithDisplay:(const rdx_presenter_display&)display callbacks:(const rdx_presenter_callbacks&)callbacks
                         handle:(rdx_presenter*)handle error:(NSString**)error;
// After the handle can reach this object: the display's stamps come through it, from another thread.
- (void)startRefreshStamps;
- (bool)beginAttempt;
- (void)attemptPresenting;
- (void)attemptEnded;
- (void)endReports;
- (bool)hasAttempt;
- (void)setLayout:(const Layout&)layout;
- (void)setProbe:(ProbeRect)probe;
- (void)setFilter:(rdx_present::Filter)filter;
// Any thread: the Metal layer holds it for the platform part (frame-rate-hint.h).
- (void)setFrameRateCap:(uint32_t)cap;
- (void)setPowerSaving:(bool)enabled;
- (void)noteInput;
- (bool)sample:(uint32_t)frameId probe:(const ProbeRect&)probe luma:(double*)luma;
- (DirectSample)newestSample;
- (std::vector<DmEntry>)takeJournal;
- (void)readStats:(rdx_presenter_stats*)stats;
// Any thread but a report's; it blocks.
- (int32_t)grab:(uint32_t)timeoutMs into:(rdx_presenter_grab**)grab;
- (bool)setDecodeErrorFault:(uint32_t)afterMs;
- (void)keepLastFrame;
- (void)displayRefresh:(int64_t)refreshUs period:(double)nominalPeriodUs;
- (void)displayChanged:(bool)moved;
- (void)displayLost;
- (void)close;
- (void)finish;
// The frame source's thread.
- (void)ingest:(const rdx_presenter_frame*)frame;
@end

@implementation RDXDirectPresenter {
  RDXLayerStack* _stack;
  rdx_presenter_display _display;      // main thread
  rdx_presenter_callbacks _callbacks;  // reports only through _gate
  rdx_presenter* _handle;
  ReportGate _gate;
  // The refresh rate report, which belongs to no attempt: open from the presenter's making until close.
  ReportGate _refreshGate;
  std::atomic<uint32_t> _reportedRefreshHz;  // the display link's thread, and 0 until a stamp gives a period
#if RDX_PRESENTER_DEVELOPMENT
  bool _decodeErrorFault;
  uint32_t _faultAfterMs;
#endif
  bool _destroyed;  // main thread
  // Main thread: the layout in force, the decoded size its drawable was sized for, and its UV sub-rect.
  Layout _layout;
  bool _hasLayout;
  CGSize _layoutDecodedSize;
  rdx_present::UvRect _layoutUvRect;
  std::atomic<bool> _closing;
  // Frame source's thread.
  rdx_present::DirectIngest _ingest;
  int64_t _rateWindowStart;
  uint32_t _rateCount;
  uint32_t _lastWidth, _lastHeight;
  // The decode backlog (§9.2): the frame thread and the decode queue only; main never takes this lock.
  std::mutex _backlogLock;
  rdx_present::DecodeBacklog _backlog;
  uint64_t _backlogGeneration;
  // Shared, lock-free.
  std::atomic<uint64_t> _seq;
  std::atomic<size_t> _queuedJobs;
  std::atomic<uint64_t> _generation;        // the ingest's current one
  std::atomic<uint64_t> _failedGeneration;  // the newest with a decode error, or 0
  std::atomic<bool> _sessionFailed;
  std::atomic<int64_t> _presentingUs;       // when this attempt entered PRESENTING, or 0
  std::atomic<int64_t> _lastInputUs;        // when local remote-control input was last sent, or 0
  std::atomic<int64_t> _decodeFaultOnsetUs;
  std::atomic<bool> _drawingStopped;
  std::atomic<bool> _layoutHidden;
  std::atomic<bool> _shown;
  std::atomic<bool> _renderScheduled;
  std::atomic<bool> _cropRedrawScheduled;
  std::atomic<uint64_t> _firstDrawnAttempt;
  DirectCounters _counters;
  rdx_present::DecodeStallWatch _stall;
  rdx_present::GlassClock _glass;
  Journal<DmEntry> _journal;
  rdx_present::GrabSlot _grab;  // answered at the end of decoded:
  os_unfair_lock _lock;  // Guards the fields below; never taken on the frame source's thread.
  rdx_present::PresentQueue<PendingFrame> _presentQueue;
  CVPixelBufferRef _lastPresented;  // retained for re-drawing when a zoomed UV crop pans over a static frame
  CGSize _drawableTarget;
  CGSize _decodedSize;  // the newest decoded frame's, for the layout's drawable
  ProbeRect _probe;
  DirectSample _sample;                                       // the newest decoded frame's
  std::array<DirectSample, RDX_PRESENTER_SAMPLES> _samples;   // by frame id, of this attempt and the rectangle in force
  // Queues and timers.
  dispatch_queue_t _decodeQueue;      // VideoToolbox
  dispatch_queue_t _renderQueue;      // drawables
  dispatch_queue_t _visibilityQueue;  // the only owner of _visibility
  dispatch_queue_t _reportQueue;      // reports that originate on the frame source's thread
  dispatch_source_t _stallTimer;
  RDXDecoder* _decoder;
  rdx_present::DirectVisibility _visibility;
  uint64_t _visibleAttempt;           // visibility queue
  bool _layerShown;                   // visibility queue
}

- (instancetype)initWithDisplay:(const rdx_presenter_display&)display callbacks:(const rdx_presenter_callbacks&)callbacks
                         handle:(rdx_presenter*)handle error:(NSString**)error {
  if (!(self = [super init])) return nil;
  _display = display;
  _callbacks = callbacks;
  _handle = handle;
  _refreshGate.Open();
  const double scale = _display.scale(_display.context);
  _stack = [[RDXLayerStack alloc] initWithScale:scale > 0 ? scale : 2 error:error];
  if (!_stack) return nil;
  [_stack setFilter:rdx_present::Filter::kAuto];
  _lock = OS_UNFAIR_LOCK_INIT;
  _layoutHidden = true;
  _generation = _ingest.generation();
  _decoder = [RDXDecoder new];
  const auto serial = [](const char* name) {
    return dispatch_queue_create(name, dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
  };
  _decodeQueue = serial("rdx.direct-media.decode");
  _renderQueue = serial("rdx.direct-media.render");
  _visibilityQueue = serial("rdx.direct-media.visibility");
  _reportQueue = serial("rdx.direct-media.report");
  _display.attach_layer(_display.context, _handle, (__bridge void*)_stack.container, (__bridge void*)_stack.layer, 1);
  [self startStallWatch];
  _glass.SetVariable(_display.is_variable_refresh(_display.context) != 0);
  return self;
}

- (void)startRefreshStamps { _display.set_refresh_stamps(_display.context, 1); }

- (void)dealloc {
  std::vector<PendingFrame> leftover;
  _presentQueue.Clear(leftover);
  ReleasePendingBuffers(leftover);
  if (_lastPresented) CVPixelBufferRelease(_lastPresented);
}

- (void)releaseSkipped:(std::vector<PendingFrame>&)dropped {
  for (const PendingFrame& item : dropped) {
    _journal.Update(item.seq, [](DmEntry& entry) { entry.state = EntryState::kSkipped; });
  }
  ReleasePendingBuffers(dropped);
}

- (void)scheduleRender {
  if (!_renderScheduled.exchange(true)) {
    __weak RDXDirectPresenter* weakSelf = self;
    dispatch_async(_renderQueue, ^{ [weakSelf render]; });
  }
}

- (int64_t)now { return _callbacks.now_us(); }

// ---- Attempts ----

// Per-attempt state starts over before the new source can deliver a frame.
- (bool)beginAttempt {
  if (_closing) return false;
  // First, so that whatever the attempt before left decoded or queued is stale before drawing is allowed again.
  const uint64_t attempt = _gate.Open();
  if (attempt == 0) return false;
  _ingest.Restart();
  _generation = _ingest.generation();
  _presentingUs = 0;
  _lastInputUs.store(0, std::memory_order_relaxed);
  _decodeFaultOnsetUs = 0;
  _drawingStopped = false;
  _stall.Reset();
  std::vector<PendingFrame> stale;
  os_unfair_lock_lock(&_lock);
  _samples = {};  // frame ids start over
  _presentQueue.Clear(stale);
  _stack.layer.hasPendingFrames = NO;
  CVPixelBufferRef prior = _lastPresented;
  _lastPresented = nullptr;
  os_unfair_lock_unlock(&_lock);
  [self releaseSkipped:stale];
  if (prior) CVPixelBufferRelease(prior);
  __weak RDXDirectPresenter* weakSelf = self;
  dispatch_async(_renderQueue, ^{
    RDXDirectPresenter* strong = weakSelf;
    if (strong) [strong->_stack flushTextureCache];
  });
  [self onVisibility:^(RDXDirectPresenter* p) {
    p->_visibleAttempt = attempt;
    p->_visibility.NewAttempt();
  }];
  return true;
}

- (bool)hasAttempt { return _gate.attempt() != 0; }
- (void)keepLastFrame {
  [self onVisibility:^(RDXDirectPresenter* p) { p->_visibility.KeepLastFrame(); }];
}
- (void)endReports { _gate.Close(); }

// The owner's event thread: no lock main may hold, nothing that waits on main.
- (void)attemptPresenting {
  _presentingUs = [self now];
  [self onVisibility:^(RDXDirectPresenter* p) { p->_visibility.Presenting(); }];
}

- (void)attemptEnded {
  const int64_t now = [self now];
  _drawingStopped = true;
  [self onVisibility:^(RDXDirectPresenter* p) { p->_visibility.Terminal(now); }];
}

// ---- Frames (their source's thread): no lock main may hold, nothing that waits on main ----

- (DmEntry)entryFor:(const rdx_presenter_frame*)frame now:(int64_t)now {
  DmEntry entry;
  entry.seq = _seq.fetch_add(1) + 1;
  entry.frame_id = frame->frame_id;
  entry.key = (frame->flags & RDX_PRESENTER_FRAME_KEY) != 0;
  entry.bytes = static_cast<uint32_t>(std::min<size_t>(frame->length, UINT32_MAX));
  entry.width = _lastWidth;
  entry.height = _lastHeight;
  if (frame->has_host_times) {
    entry.capture = UsToMs(frame->capture_us);
    entry.encoded = UsToMs(frame->encoded_us);
    entry.sent_first = UsToMs(frame->sent_first_us);
    entry.sent_last = UsToMs(frame->sent_last_us);
    entry.clock_error = frame->clock_error_us / 1000.0;
  }
  entry.recv_first = UsToMs(frame->recv_first_us);
  entry.recv_last = UsToMs(frame->recv_last_us);
  entry.complete = UsToMs(frame->complete_us);
  entry.submitted = UsToMs(now);
  return entry;
}

#if RDX_PRESENTER_DEVELOPMENT
// Development fault decode_error (§13.5): from after_ms past PRESENTING every delivered frame is a decode error. Its
// onset is that moment, as the endpoint records the onset of its network faults.
- (bool)decodeFaultActive:(int64_t)now {
  if (!_decodeErrorFault) return false;
  const int64_t presenting = _presentingUs.load();
  const int64_t onset = presenting + int64_t{_faultAfterMs} * 1000;
  if (presenting == 0 || now < onset) return false;
  int64_t none = 0;
  _decodeFaultOnsetUs.compare_exchange_strong(none, onset);
  return true;
}
#endif

- (void)ingest:(const rdx_presenter_frame*)frame {
  if (_closing) return;
  const int64_t now = [self now];
  const uint64_t attempt = _gate.attempt();
  DmEntry entry = [self entryFor:frame now:now];
  const uint32_t frame_id = frame->frame_id;
  const rdx_presenter_callbacks callbacks = _callbacks;
#if RDX_PRESENTER_DEVELOPMENT
  if ([self decodeFaultActive:now]) {
    entry.state = EntryState::kFailed;
    _counters.decode_errors++;
    [self report:attempt entry:entry call:^{ callbacks.decode_failed(callbacks.context, frame_id); }];
    return;
  }
#endif
  if (now - _rateWindowStart >= 1000000) {
    _rateWindowStart = now;
    _rateCount = 0;
  }
  auto job = std::make_shared<DirectDecodeJob>();
  const bool refused = !frame->data || frame->length == 0 || frame->length > kMaxFrameBytes || ++_rateCount > kMaxSubmitsPerSecond;
  // A new ingest generation (a resync, or a new attempt) left every queued job stale: none waits for the decoder any
  // more, although each still leaves the decode queue unused.
  const auto forgetStale = [&] {
    if (_ingest.generation() == _backlogGeneration) return;
    _backlogGeneration = _ingest.generation();
    _backlog.Dropped();
  };
  bool backlog;
  {
    std::lock_guard<std::mutex> guard(_backlogLock);
    forgetStale();
    backlog = _backlog.Exceeded(now);
  }
  // The one copy: the slices into the decode job (ToAvcc). HEVC 4:4:4 uses identical HEVC Annex-B
  // framing and VPS/SPS/PPS parsing; video.mm selects the 4:4:4 pixel format from the parsed SPS.
  const uint16_t ingestCodec =
      frame->codec == RDX_PRESENTER_CODEC_HEVC_444 ? rdx_present::kCodecHevc : frame->codec;
  const rdx_present::DirectDecision decision = refused ? _ingest.Reject()
      : _ingest.Ingest(ingestCodec, frame->data, frame->length, _queuedJobs.load(), backlog, _failedGeneration.load(), job->job);
  _generation = _ingest.generation();
  {
    std::lock_guard<std::mutex> guard(_backlogLock);
    forgetStale();
    if (decision.action == rdx_present::DirectAction::kDecode) job->ticket = _backlog.Queued(now);
  }
  if (decision.action == rdx_present::DirectAction::kDecode) {
    _lastWidth = entry.width = job->job.width;
    _lastHeight = entry.height = job->job.height;
    job->attempt = attempt;
    job->entry = entry;
    _queuedJobs++;
    __weak RDXDirectPresenter* weakSelf = self;
    dispatch_async(_decodeQueue, ^{ [weakSelf decode:job]; });
    return;
  }
  entry.state = EntryState::kSkipped;
  if (decision.action == rdx_present::DirectAction::kSkip) {
    [self report:attempt entry:entry call:nil];
    return;
  }
  _counters.key_requests++;
  const uint32_t reason = decision.reason;
  [self report:attempt entry:entry call:^{ callbacks.request_keyframe(callbacks.context, frame_id, reason); }];
}

// From the frame thread: the journal and the owner's reports happen on the report queue, never under a lock on this
// thread.
- (void)report:(uint64_t)attempt entry:(const DmEntry&)entry call:(void (^)(void))call {
  __weak RDXDirectPresenter* weakSelf = self;
  const DmEntry copy = entry;
  dispatch_async(_reportQueue, ^{
    RDXDirectPresenter* strong = weakSelf;
    if (!strong) return;
    strong->_journal.Add(copy);
    if (call) strong->_gate.With(attempt, [&] { call(); });
  });
}

// ---- Decode (decode queue) ----

- (void)decode:(std::shared_ptr<DirectDecodeJob>)work {
  _queuedJobs--;
  {
    std::lock_guard<std::mutex> guard(_backlogLock);
    _backlog.Handed(work->ticket);
  }
  if (_closing) return;
  DmEntry& entry = work->entry;
  const rdx_present::DirectJob& job = work->job;
  if (work->attempt != _gate.attempt() || job.generation != _generation.load()) {
    entry.state = EntryState::kSkipped;
    _journal.Add(entry);
    return;
  }
  _journal.Add(entry);
  const uint64_t attempt = work->attempt, seq = entry.seq, generation = job.generation;
  const uint32_t frame_id = entry.frame_id;
  if (_sessionFailed.exchange(false)) [_decoder sessionFailed];
  const uint64_t sessions = _decoder.sessions;
  const bool ready = job.codec == rdx_present::kCodecHevc ? [_decoder prepareHevcVps:job.vps sps:job.sps pps:job.pps]
                     : job.codec == rdx_present::kCodecAv1 ? [_decoder prepareAv1SequenceHeader:job.sps info:job.av1_info]
                                                           : [_decoder prepareSps:job.sps pps:job.pps info:job.sps_info];
  if (_decoder.sessions != sessions) _sessionFailed = false;
  if (!ready) {
    [self failDecode:attempt seq:seq frameId:frame_id generation:generation];
    return;
  }
  const uint32_t width = job.width, height = job.height;
  _stall.Handed(seq, [self now]);
  const bool submitted = [_decoder decode:std::move(work->job.avcc) output:^(OSStatus result, CVImageBufferRef image) {
    self->_stall.Completed(seq);
    if (self->_closing || attempt != self->_gate.attempt() || generation != self->_generation.load()) return;
    if (result != noErr || !image) {
      [self failDecode:attempt seq:seq frameId:frame_id generation:generation];
      return;
    }
    [self decoded:image attempt:attempt seq:seq frameId:frame_id width:width height:height];
  }];
  if (!submitted) {
    _stall.Completed(seq);
    [self failDecode:attempt seq:seq frameId:frame_id generation:generation];
  }
}

// Decode queue or VideoToolbox's output thread. The owner's endpoint requests the key frame and counts failures (§9.2).
- (void)failDecode:(uint64_t)attempt seq:(uint64_t)seq frameId:(uint32_t)frameId generation:(uint64_t)generation {
  _journal.Update(seq, [](DmEntry& entry) { entry.state = EntryState::kFailed; });
  _counters.decode_errors++;
  _sessionFailed = true;
  uint64_t recorded = _failedGeneration.load();
  while (recorded < generation && !_failedGeneration.compare_exchange_weak(recorded, generation)) {}
  _gate.With(attempt, [&] { _callbacks.decode_failed(_callbacks.context, frameId); });
}

- (void)decoded:(CVImageBufferRef)image attempt:(uint64_t)attempt seq:(uint64_t)seq frameId:(uint32_t)frameId
          width:(uint32_t)width height:(uint32_t)height {
  const int64_t now = [self now];
  os_unfair_lock_lock(&_lock);
  const ProbeRect probe = _probe;
  os_unfair_lock_unlock(&_lock);
  const double luma = LumaOf(image, probe);
  std::vector<PendingFrame> dropped;
  bool resized = false;
  bool notifyQueued = false;
  uint64_t grabTicket = 0;
  // Hold _gate's shared lock and re-check `attempt == _gate.attempt()` before mutating per-attempt state,
  // so beginAttempt() waits before clearing _samples/_presentQueue and late callbacks from an earlier attempt
  // cannot corrupt samples, evict a newer attempt's keyframe, or answer grabs with stale images.
  const bool current = _gate.WhileAttempt(attempt, [&](bool reporting) {
    _journal.Update(seq, [&](DmEntry& entry) {
      entry.decoded = UsToMs(now);
      entry.luma = luma;
      entry.state = EntryState::kDecoded;
    });
    _counters.decoded++;
    // Before the report, so that an owner told of the frame can ask for its sample.
    os_unfair_lock_lock(&_lock);
    _sample = {true, frameId, luma, now};
    // Only a sample of the rectangle still in force answers for its frame.
    if (SameRect(probe, _probe)) _samples[frameId % _samples.size()] = _sample;
    os_unfair_lock_unlock(&_lock);
    const bool hidden = _layoutHidden.load();
    if (reporting) _callbacks.decoded(_callbacks.context, frameId, now, hidden ? 1 : 0, width, height);
    CVPixelBufferRetain(image);
    const bool paced = _stack.layer.displayLinkPaced && !hidden;
    os_unfair_lock_lock(&_lock);
    resized = !CGSizeEqualToSize(_decodedSize, CGSizeMake(width, height));
    _decodedSize = CGSizeMake(width, height);
    const bool sized = _drawableTarget.width >= 1 && _drawableTarget.height >= 1;
    PendingFrame pending{image, attempt, seq, frameId};
    if (paced && sized) {
      _presentQueue.Put(std::move(pending), now, dropped);
      notifyQueued = true;
    } else {
      _presentQueue.ReplaceAll(std::move(pending), dropped);
    }
    _stack.layer.hasPendingFrames = sized && !_presentQueue.empty();
    os_unfair_lock_unlock(&_lock);
    // Claim any waiting grab only while this attempt is still current and open.
    if (reporting && _grab.IsWanted()) grabTicket = _grab.Claim();
  });
  if (!current) {
    _journal.Update(seq, [](DmEntry& entry) { entry.state = EntryState::kSkipped; });
    return;
  }
  [self releaseSkipped:dropped];
  if (resized) {
    __weak RDXDirectPresenter* weakSelf = self;
    dispatch_async(dispatch_get_main_queue(), ^{ [weakSelf decodedSizeChanged]; });
  }
  if (notifyQueued) {
    if (void (^queued)(void) = _stack.layer.frameQueued) queued();
  } else {
    [self scheduleRender];
  }
  // After the frame is on its way to the screen, so that a grab never delays it. `image` stays valid until this
  // decoder callback returns. One flag read while nobody asks.
  if (grabTicket) _grab.Answer(grabTicket, GrabOf(image, frameId));
}

- (void)startStallWatch {
  _stallTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
      dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0));
  dispatch_source_set_timer(_stallTimer, dispatch_time(DISPATCH_TIME_NOW, kStallCheckUs * 1000), kStallCheckUs * 1000,
                            kStallCheckUs * 100);
  __weak RDXDirectPresenter* weakSelf = self;
  // A hung VideoToolbox call blocks the decode queue, so the watch runs off it.
  dispatch_source_set_event_handler(_stallTimer, ^{
    RDXDirectPresenter* strong = weakSelf;
    if (!strong || !strong->_stall.Stalled([strong now])) return;
    strong->_gate.With(strong->_gate.attempt(), [&] { strong->_callbacks.decode_stalled(strong->_callbacks.context); });
  });
  dispatch_resume(_stallTimer);
}

// ---- Render and present (render queue) ----

- (void)render {
  _renderScheduled = false;
  if (_closing) return;
  const int64_t renderUs = [self now];
  os_unfair_lock_lock(&_lock);
  const bool pending = !_presentQueue.empty();
  const bool sized = _drawableTarget.width >= 1 && _drawableTarget.height >= 1;
  os_unfair_lock_unlock(&_lock);
  if (!pending || !sized) return;
  // The drawable wait comes first so in non-paced mode the newest decoded frame wins, and in display-link-paced mode
  // the adaptive depth-2 FIFO drains one frame (trimming the cushion on calm cadence, max hold, or recent input) for
  // this refresh.
  id<CAMetalDrawable> drawable = [_stack.layer nextDrawable];
  const int64_t drawableUs = [self now];
  const bool paced = _stack.layer.displayLinkPaced && !_layoutHidden.load();
  const int64_t lastInputUs = _lastInputUs.load(std::memory_order_relaxed);
  const bool interactive =
      lastInputUs > 0 &&
      (drawableUs <= lastInputUs || (drawableUs - lastInputUs) <= rdx_present::kPresentInteractiveWindowUs);
  PendingFrame taken{};
  std::vector<PendingFrame> trimmed;
  os_unfair_lock_lock(&_lock);
  const bool popped =
      paced ? _presentQueue.PopPaced(taken, drawableUs, trimmed, interactive) : _presentQueue.PopLatest(taken, trimmed);
  const bool stillSized = _drawableTarget.width >= 1 && _drawableTarget.height >= 1;
  _stack.layer.hasPendingFrames = stillSized && !_presentQueue.empty();
  os_unfair_lock_unlock(&_lock);
  [self releaseSkipped:trimmed];
  if (!popped || !taken.buffer) return;
  CVPixelBufferRef frame = taken.buffer;
  const uint64_t attempt = taken.attempt, seq = taken.seq;
  const uint32_t frameId = taken.frame_id;
  // After a failure or stop the layer keeps its last frame (the fallback hold): nothing new is drawn.
  if (!drawable || _drawingStopped.load() || attempt != _gate.attempt()) {
    _journal.Update(seq, [](DmEntry& entry) { entry.state = EntryState::kSkipped; });
    CVPixelBufferRelease(frame);
    return;
  }
  // The layer keeps drawing while the layout hides it, so it shows the newest frame when the layout shows it again;
  // only a drawable on a shown layer, or the attempt's first while the layout is visible, counts as presented.
  const bool first = _firstDrawnAttempt.load() != attempt;
  _journal.Update(seq, [&](DmEntry& entry) {
    entry.render = UsToMs(renderUs);
    entry.drawable = UsToMs(drawableUs);
  });
  // Before the commit: the display link prepares refreshes about 24 ms ahead, so the next stamp can already show it.
  _glass.LayerPresents();
  // Retain before committing draw so Metal's completion callback cannot free `frame` before `_lastPresented` takes it.
  CVPixelBufferRetain(frame);
  __weak RDXDirectPresenter* weakSelf = self;
  const BOOL drawn = [_stack draw:frame drawable:drawable presented:^(CFTimeInterval at) {
    [weakSelf presented:attempt seq:seq frameId:frameId at:at first:first];
  } completed:^{
    RDXDirectPresenter* strong = weakSelf;
    const double done = strong ? UsToMs([strong now]) : NAN;
    CVPixelBufferRelease(frame);
    if (strong) strong->_journal.Update(seq, [done](DmEntry& entry) { entry.gpu_done = done; });
  }];
  if (!drawn) {
    CVPixelBufferRelease(frame);
    CVPixelBufferRelease(frame);
    _journal.Update(seq, [](DmEntry& entry) {
      entry.render = entry.drawable = NAN;  // never rendered
      entry.state = EntryState::kSkipped;
    });
    return;
  }
  // Keep the last drawn frame so panning a cropped zoomed viewport on a static screen can redraw immediately.
  os_unfair_lock_lock(&_lock);
  CVPixelBufferRef previous = _lastPresented;
  _lastPresented = frame;
  os_unfair_lock_unlock(&_lock);
  if (previous) CVPixelBufferRelease(previous);
  // The layer shows together with the attempt's first drawable.
  if (first) {
    _firstDrawnAttempt = attempt;
    [self onVisibility:^(RDXDirectPresenter* p) {
      if (p->_visibleAttempt == attempt) p->_visibility.FirstDrawable();
    }];
  }
}

// Render queue: re-draws the retained last frame after a zoomed UV crop change on a static screen.
- (void)redrawCrop {
  _cropRedrawScheduled = false;
  if (_closing || _drawingStopped.load()) return;
  os_unfair_lock_lock(&_lock);
  const bool skip = !_presentQueue.empty() || !_lastPresented || !(_drawableTarget.width >= 1 && _drawableTarget.height >= 1);
  CVPixelBufferRef frame = skip ? nullptr : _lastPresented;
  if (frame) CVPixelBufferRetain(frame);
  os_unfair_lock_unlock(&_lock);
  if (!frame) return;
  id<CAMetalDrawable> drawable = [_stack.layer nextDrawable];
  if (!drawable || _closing || _drawingStopped.load()) {
    CVPixelBufferRelease(frame);
    return;
  }
  const BOOL drawn = [_stack draw:frame drawable:drawable presented:^(CFTimeInterval) {} completed:^{
    CVPixelBufferRelease(frame);
  }];
  if (!drawn) CVPixelBufferRelease(frame);
}

// Metal's presentation thread. presentedTime is mach host time, the clock the owner's must be.
- (void)presented:(uint64_t)attempt seq:(uint64_t)seq frameId:(uint32_t)frameId at:(CFTimeInterval)at first:(bool)first {
  const bool shown = !_layoutHidden.load() && (first || _shown.load());
  const int64_t presented = at > 0 && shown ? static_cast<int64_t>(std::llround(at * 1e6)) : 0;
  const int64_t glass = _glass.Glass(presented);
  _journal.Update(seq, [&](DmEntry& entry) {
    entry.presented = presented ? UsToMs(presented) : NAN;
    entry.glass = glass ? UsToMs(glass) : NAN;
    entry.state = presented ? EntryState::kPresented : EntryState::kNotPresented;
  });
  if (!presented) return;
  _counters.presented++;
  _gate.With(attempt, [&] { _callbacks.presented(_callbacks.context, frameId, presented, glass); });
}

// ---- Visibility (its own serial queue) ----

- (void)onVisibility:(void (^)(RDXDirectPresenter* presenter))change {
  __weak RDXDirectPresenter* weakSelf = self;
  dispatch_async(_visibilityQueue, ^{
    RDXDirectPresenter* strong = weakSelf;
    if (!strong) return;
    change(strong);
    [strong applyVisibility];
  });
}

- (void)applyVisibility {
  const int64_t now = [self now];
  const bool shown = _visibility.Shown(now);
  _shown = shown;
  if (shown != _layerShown) {
    _layerShown = shown;
    [_stack setLayerHidden:!shown];
  }
  const int64_t ends = _visibility.HoldEndsAt();
  if (ends > now) {
    __weak RDXDirectPresenter* weakSelf = self;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (ends - now) * 1000), _visibilityQueue, ^{ [weakSelf applyVisibility]; });
  }
}

// ---- Glass times (§11.6): the display's refresh stamps, from the platform part ----

// The display link's thread.
- (void)displayRefresh:(int64_t)refreshUs period:(double)nominalPeriodUs {
  _glass.Refresh(refreshUs, nominalPeriodUs);
  [self reportRefreshRate:nominalPeriodUs];
  if (!_closing && !_drawingStopped.load() && _stack.layer.displayLinkPaced && _stack.layer.hasPendingFrames) {
    [self scheduleRender];
  }
}

// The owner hears the display's rate when a stamp first gives one and whenever a later stamp gives another (the window
// moved to another display, or the display changed mode): once for each change, not for each refresh.
- (void)reportRefreshRate:(double)nominalPeriodUs {
  if (!_callbacks.display_refresh_hz || !(nominalPeriodUs > 0)) return;
  const double hertz = std::round(1e6 / nominalPeriodUs);
  // A rate that rounds to nothing, or beyond what the report holds, is no rate.
  if (!(hertz >= 1 && hertz <= UINT32_MAX)) return;
  const uint32_t hz = static_cast<uint32_t>(hertz);
  if (_reportedRefreshHz.exchange(hz) == hz) return;
  _refreshGate.With(_refreshGate.attempt(), [&] { _callbacks.display_refresh_hz(_callbacks.context, hz); });
}

- (void)displayChanged:(bool)moved {
  if (_destroyed) return;
  _glass.SetVariable(_display.is_variable_refresh(_display.context) != 0);
  if (moved) _glass.Clear();
}

// ---- Layout and probe (main thread) ----

- (void)setLayout:(const Layout&)layout {
  if (_destroyed) return;
  if (_display.will_layout) _display.will_layout(_display.context);
  _layout = layout;
  _hasLayout = true;
  [self applyLayoutInForce];
  const bool visible = layout.visible && layout.width * layout.zoom >= 1 && layout.height * layout.zoom >= 1;
  _layoutHidden = !visible;
  [self onVisibility:^(RDXDirectPresenter* p) { p->_visibility.Layout(visible); }];
}

// The layout in force on the layer stack, its drawable sized for the newest decoded frame.
- (void)applyLayoutInForce {
  os_unfair_lock_lock(&_lock);
  const CGSize decoded = _decodedSize;
  os_unfair_lock_unlock(&_lock);
  const CGSize target = [_stack applyLayout:_layout scale:_display.scale(_display.context) decoded:decoded];
  _layoutDecodedSize = decoded;
  const rdx_present::UvRect uv = [_stack uvRect];
  const bool uvChanged = uv != _layoutUvRect;
  _layoutUvRect = uv;
  os_unfair_lock_lock(&_lock);
  _drawableTarget = target;
  const bool hasLast = _lastPresented != nullptr;
  const bool sized = target.width >= 1 && target.height >= 1;
  const bool hasPending = sized && !_presentQueue.empty();
  _stack.layer.hasPendingFrames = hasPending;
  os_unfair_lock_unlock(&_lock);
  if (hasPending && !_closing && !_drawingStopped.load()) {
    if (_stack.layer.displayLinkPaced) {
      if (void (^queued)(void) = _stack.layer.frameQueued) queued();
    } else {
      [self scheduleRender];
    }
  }
  if (uvChanged && hasLast && !_closing && !_drawingStopped.load() && !_cropRedrawScheduled.exchange(true)) {
    __weak RDXDirectPresenter* weakSelf = self;
    dispatch_async(_renderQueue, ^{ [weakSelf redrawCrop]; });
  }
}

// A frame of another size was decoded: a zoomed picture's drawable depends on it (DrawableSize).
- (void)decodedSizeChanged {
  if (_destroyed || !_hasLayout) return;
  os_unfair_lock_lock(&_lock);
  const CGSize decoded = _decodedSize;
  os_unfair_lock_unlock(&_lock);
  if (!CGSizeEqualToSize(decoded, _layoutDecodedSize)) [self applyLayoutInForce];
}

// Any thread; the render queue reads it at its next draw.
- (void)setFilter:(rdx_present::Filter)filter { [_stack setFilter:filter]; }
- (void)setFrameRateCap:(uint32_t)cap { _stack.layer.frameRateCap = cap; }
- (void)setPowerSaving:(bool)enabled { _stack.layer.harmonicStepDown = enabled ? YES : NO; }
- (void)noteInput {
  if (_closing.load(std::memory_order_relaxed)) return;
  const int64_t now = [self now];
  if (now > 0) _lastInputUs.store(now, std::memory_order_relaxed);
}

- (void)setProbe:(ProbeRect)probe {
  os_unfair_lock_lock(&_lock);
  if (!SameRect(probe, _probe)) _samples = {};
  _probe = probe;
  os_unfair_lock_unlock(&_lock);
}

- (bool)sample:(uint32_t)frameId probe:(const ProbeRect&)probe luma:(double*)luma {
  bool known = false;
  os_unfair_lock_lock(&_lock);
  if (!SameRect(probe, _probe)) {
    _samples = {};
    _probe = probe;
  } else {
    const DirectSample& sample = _samples[frameId % _samples.size()];
    known = sample.set && sample.frame_id == frameId && !std::isnan(sample.luma);
    if (known) *luma = sample.luma;
  }
  os_unfair_lock_unlock(&_lock);
  return known;
}

- (std::vector<DmEntry>)takeJournal { return _journal.Take(UsToMs([self now])); }

- (DirectSample)newestSample {
  os_unfair_lock_lock(&_lock);
  const DirectSample sample = _sample;
  os_unfair_lock_unlock(&_lock);
  return sample;
}

- (void)readStats:(rdx_presenter_stats*)stats {
  stats->shown = _shown.load() ? 1 : 0;
  stats->decoded = _counters.decoded.load();
  stats->presented = _counters.presented.load();
  stats->decode_errors = _counters.decode_errors.load();
  stats->key_requests = _counters.key_requests.load();
  stats->decode_fault_onset_us = _decodeFaultOnsetUs.load();
}

- (int32_t)grab:(uint32_t)timeoutMs into:(rdx_presenter_grab**)grab {
  void* picture = nullptr;
  switch (_grab.Ask(timeoutMs, &picture, [] {})) {
    case rdx_present::GrabSlot::Outcome::kAnswered:
      *grab = static_cast<rdx_presenter_grab*>(picture);
      return RDX_PRESENTER_OK;
    case rdx_present::GrabSlot::Outcome::kTimedOut: return RDX_PRESENTER_UNAVAILABLE;
    case rdx_present::GrabSlot::Outcome::kFailed: return RDX_PRESENTER_INTERNAL;
    case rdx_present::GrabSlot::Outcome::kBusy:
    case rdx_present::GrabSlot::Outcome::kClosed: break;
  }
  return RDX_PRESENTER_INVALID_STATE;
}

- (bool)setDecodeErrorFault:(uint32_t)afterMs {
#if RDX_PRESENTER_DEVELOPMENT
  _decodeErrorFault = true;
  _faultAfterMs = afterMs;
  return true;
#else
  (void)afterMs;
  return false;
#endif
}

// ---- Teardown (main thread) ----

- (void)displayLost {
  [_stack setLayerHidden:YES];
  [self onVisibility:^(RDXDirectPresenter* p) { p->_visibility.Destroyed(); }];
}

- (void)close {
  if (_destroyed) return;
  _destroyed = true;
  _closing = true;
  [_stack setLayerHidden:YES];
  _display.attach_layer(_display.context, _handle, (__bridge void*)_stack.container, (__bridge void*)_stack.layer, 0);
  [self onVisibility:^(RDXDirectPresenter* p) { p->_visibility.Destroyed(); }];
  _display.set_refresh_stamps(_display.context, 0);
  dispatch_source_cancel(_stallTimer);
  // No report runs after this. Nothing a report waits for waits on main.
  _gate.Shut();
  _refreshGate.Shut();
  _grab.Close();
}

// After close, once the owner's frame source can no longer submit.
- (void)finish {
  RDXDecoder* decoder = _decoder;
  // The decode queue's last block: every job before it has run. It is not waited for: a hung decoder must not hang
  // the main thread.
  dispatch_async(_decodeQueue, ^{ [decoder releaseSession]; });
  __weak RDXDirectPresenter* weakSelf = self;
  dispatch_async(_renderQueue, ^{
    RDXDirectPresenter* strong = weakSelf;
    if (!strong) return;
    std::vector<PendingFrame> leftover;
    os_unfair_lock_lock(&strong->_lock);
    strong->_presentQueue.Clear(leftover);
    strong->_stack.layer.hasPendingFrames = NO;
    CVPixelBufferRef lastPresented = strong->_lastPresented;
    strong->_lastPresented = nullptr;
    os_unfair_lock_unlock(&strong->_lock);
    ReleasePendingBuffers(leftover);
    if (lastPresented) CVPixelBufferRelease(lastPresented);
    [strong->_stack flushTextureCache];
  });
  if (_display.release) _display.release(_display.context);
}
@end

// ---- The C interface (rdx_presenter.h) ----

struct rdx_presenter {
  RDXDirectPresenter* core = nil;
};

namespace {

bool Finite(std::initializer_list<double> values) {
  return std::all_of(values.begin(), values.end(), [](double value) { return std::isfinite(value); });
}

bool Complete(const rdx_presenter_display* display) {
  return display->attach_layer && display->set_refresh_stamps && display->is_variable_refresh && display->scale;
}

bool Complete(const rdx_presenter_callbacks* callbacks) {
  return callbacks && callbacks->struct_size >= sizeof(*callbacks) && callbacks->now_us && callbacks->decoded &&
         callbacks->presented && callbacks->decode_failed && callbacks->decode_stalled && callbacks->request_keyframe;
}

// Whether the owner's clock is the mach host clock, give or take what no two readings of one clock differ by.
bool OnHostClock(const rdx_presenter_callbacks* callbacks) {
  const int64_t host = static_cast<int64_t>(std::llround(CACurrentMediaTime() * 1e6));
  return std::llabs(callbacks->now_us() - host) <= kMaxClockDifferenceUs;
}

bool ProbeOf(double x0, double y0, double x1, double y1, ProbeRect& probe) {
  if (!Finite({x0, y0, x1, y1}) || x0 < 0 || y0 < 0 || x1 > 1 || y1 > 1 || x1 <= x0 || y1 <= y0) return false;
  probe = {true, x0, y0, x1, y1};
  return true;
}

}  // namespace

int32_t rdx_presenter_create(const rdx_presenter_display* display, const rdx_presenter_callbacks* callbacks,
                             rdx_presenter** out_presenter) {
  // Off the main thread nothing is touched: the display's functions, release among them, belong to that thread.
  if (![NSThread isMainThread]) return RDX_PRESENTER_INVALID_STATE;
  if (!display || display->struct_size < sizeof(*display)) return RDX_PRESENTER_INVALID_ARGUMENT;
  const auto refuse = [&](int32_t status) {
    if (display->release) display->release(display->context);
    return status;
  };
  if (!out_presenter || !Complete(display) || !Complete(callbacks) || !OnHostClock(callbacks))
    return refuse(RDX_PRESENTER_INVALID_ARGUMENT);
  auto presenter = std::make_unique<rdx_presenter>();
  NSString* error = nil;
  presenter->core = [[RDXDirectPresenter alloc] initWithDisplay:*display callbacks:*callbacks handle:presenter.get() error:&error];
  if (!presenter->core) return refuse(RDX_PRESENTER_UNAVAILABLE);
  [presenter->core startRefreshStamps];
  *out_presenter = presenter.release();
  return RDX_PRESENTER_OK;
}

void rdx_presenter_close(rdx_presenter* presenter) {
  if (presenter) [presenter->core close];
}

void rdx_presenter_destroy(rdx_presenter* presenter) {
  if (!presenter) return;
  [presenter->core close];
  [presenter->core finish];
  delete presenter;
}

int32_t rdx_presenter_attempt_begin(rdx_presenter* presenter) {
  if (!presenter) return RDX_PRESENTER_INVALID_ARGUMENT;
  return [presenter->core beginAttempt] ? RDX_PRESENTER_OK : RDX_PRESENTER_INVALID_STATE;
}

void rdx_presenter_attempt_presenting(rdx_presenter* presenter) {
  if (presenter) [presenter->core attemptPresenting];
}

void rdx_presenter_attempt_ended(rdx_presenter* presenter) {
  if (presenter) [presenter->core attemptEnded];
}

void rdx_presenter_reports_end(rdx_presenter* presenter) {
  if (presenter) [presenter->core endReports];
}

namespace {

bool HardwareAv1Supported() {
  if (!VTIsHardwareDecodeSupported(rdx_present::kVideoCodecTypeAv1)) return false;
#if !TARGET_OS_OSX
  return true;
#else
  // AV1-ISOBMFF av1C derived from the presenter's real baseline fixture sequence header.
  static const uint8_t kAv1C[] = {
      0x81, 0x00, 0x0c, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x03, 0xbf, 0xfc, 0x79, 0xb5, 0xf2, 0x00, 0x80};
  NSDictionary* extensions = @{
    (__bridge NSString*)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms:
        @{@"av1C": [NSData dataWithBytes:kAv1C length:sizeof(kAv1C)]},
  };
  CMVideoFormatDescriptionRef format = nullptr;
  if (CMVideoFormatDescriptionCreate(kCFAllocatorDefault, rdx_present::kVideoCodecTypeAv1, 256, 144,
                                     (__bridge CFDictionaryRef)extensions, &format) != noErr ||
      !format) {
    if (format) CFRelease(format);
    return false;
  }
  NSDictionary* decoder = @{
    (__bridge NSString*)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: @YES,
  };
  NSDictionary* output = @{
    (__bridge NSString*)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
    (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey: @YES,
    (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{},
  };
  VTDecompressionSessionRef session = nullptr;
  const OSStatus status = VTDecompressionSessionCreate(kCFAllocatorDefault, format, (__bridge CFDictionaryRef)decoder,
                                                       (__bridge CFDictionaryRef)output, nullptr, &session);
  const bool supported = status == noErr && session;
  if (session) {
    VTDecompressionSessionInvalidate(session);
    CFRelease(session);
  }
  CFRelease(format);
  return supported;
#endif
}

// Probes whether VideoToolbox can create a hardware-accelerated HEVC Main 4:4:4 (8-bit, chroma_format_idc = 3)
// decompression session with a 4:4:4 biplanar output surface.
bool HardwareHevc444Supported() {
  if (!VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC)) return false;
  // Minimal compliant H.265 Main 4:4:4 (RExt, profile_idc=4, Level 3.1, 256x256, 8-bit 4:4:4) VPS/SPS/PPS.
  static const uint8_t kVps[] = {
      0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03,
      0x00, 0xbe, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x5d, 0x2c, 0x09};
  static const uint8_t kSps[] = {
      0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0xbe, 0x08, 0x00, 0x00, 0x03,
      0x00, 0x00, 0x5d, 0x90, 0x01, 0x01, 0x00, 0x80, 0xb2, 0x97, 0x25, 0xe1, 0x04};
  static const uint8_t kPps[] = {0x44, 0x01, 0xc0, 0x71, 0x81, 0x12};
  const uint8_t* sets[3] = {kVps, kSps, kPps};
  const size_t sizes[3] = {sizeof(kVps), sizeof(kSps), sizeof(kPps)};
  CMVideoFormatDescriptionRef format = nullptr;
  if (CMVideoFormatDescriptionCreateFromHEVCParameterSets(kCFAllocatorDefault, 3, sets, sizes, 4, nullptr, &format) !=
          noErr ||
      !format) {
    return false;
  }
#if TARGET_OS_OSX
  NSDictionary* decoder = @{
    (__bridge NSString*)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: @YES,
  };
#else
  NSDictionary* decoder = nil;
#endif
  // '444v' (8-bit 4:4:4 biplanar), falling back to 'x444' (10-bit 4:4:4 biplanar).
  const OSType formats[2] = {0x34343476u, 0x78343434u};
  bool supported = false;
  for (OSType pixelFormat : formats) {
    NSDictionary* output = @{
      (__bridge NSString*)kCVPixelBufferPixelFormatTypeKey: @(pixelFormat),
      (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey: @YES,
      (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey: @{},
    };
    VTDecompressionSessionRef session = nullptr;
    const OSStatus status = VTDecompressionSessionCreate(kCFAllocatorDefault, format, (__bridge CFDictionaryRef)decoder,
                                                         (__bridge CFDictionaryRef)output, nullptr, &session);
    if (status == noErr && session) {
#if TARGET_OS_OSX
      supported = true;
#else
      // On iOS/iPadOS where RequireHardwareAcceleratedVideoDecoder is unavailable, require positive
      // confirmation from VideoToolbox; fail closed when the property is unsupported or omitted.
      supported = false;
      CFTypeRef hw = nullptr;
      if (VTSessionCopyProperty(session, CFSTR("UsingHardwareAcceleratedVideoDecoder"), kCFAllocatorDefault, &hw) ==
              noErr &&
          hw) {
        if (CFGetTypeID(hw) == CFBooleanGetTypeID()) {
          supported = CFBooleanGetValue(static_cast<CFBooleanRef>(hw));
        }
        CFRelease(hw);
      }
#endif
      VTDecompressionSessionInvalidate(session);
      CFRelease(session);
      if (supported) break;
    }
  }
  CFRelease(format);
  return supported;
}

}  // namespace

uint32_t rdx_presenter_hardware_codecs(void) {
  static const uint32_t codecs = (1u << (RDX_PRESENTER_CODEC_H264 - 1)) |
      (VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) ? 1u << (RDX_PRESENTER_CODEC_HEVC - 1) : 0u) |
      (HardwareAv1Supported() ? 1u << (RDX_PRESENTER_CODEC_AV1 - 1) : 0u) |
      (HardwareHevc444Supported() ? 1u << (RDX_PRESENTER_CODEC_HEVC_444 - 1) : 0u);
  return codecs;
}

int32_t rdx_presenter_frame_submit(rdx_presenter* presenter, const rdx_presenter_frame* frame) {
  if (!presenter || !frame || frame->struct_size < sizeof(*frame)) return RDX_PRESENTER_INVALID_ARGUMENT;
  if (![presenter->core hasAttempt]) return RDX_PRESENTER_INVALID_STATE;
  [presenter->core ingest:frame];
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_set_layout(rdx_presenter* presenter, const rdx_presenter_layout* layout) {
  if (!presenter || !layout || layout->struct_size < sizeof(*layout) || layout->hole_count > RDX_PRESENTER_MAX_HOLES ||
      (layout->hole_count && !layout->holes) ||
      !Finite({layout->x, layout->y, layout->width, layout->height, layout->zoom}) || !(layout->zoom > 0))
    return RDX_PRESENTER_INVALID_ARGUMENT;
  if (![NSThread isMainThread]) return RDX_PRESENTER_INVALID_STATE;
  Layout applied;
  applied.x = layout->x;
  applied.y = layout->y;
  applied.width = layout->width;
  applied.height = layout->height;
  applied.zoom = layout->zoom;
  applied.visible = layout->visible != 0;
  for (size_t i = 0; i < layout->hole_count; ++i) {
    const rdx_presenter_rect& hole = layout->holes[i];
    if (!Finite({hole.x, hole.y, hole.width, hole.height})) return RDX_PRESENTER_INVALID_ARGUMENT;
    applied.holes.push_back(CGRectMake(hole.x, hole.y, hole.width, hole.height));
  }
  [presenter->core setLayout:applied];
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_set_size(rdx_presenter* presenter, double width, double height) {
  rdx_presenter_layout layout{};
  layout.struct_size = sizeof(layout);
  layout.visible = 1;
  layout.width = width;
  layout.height = height;
  layout.zoom = 1;
  return rdx_presenter_set_layout(presenter, &layout);
}

int32_t rdx_presenter_set_filter(rdx_presenter* presenter, uint32_t filter) {
  if (!presenter || filter > RDX_PRESENTER_FILTER_SHARP) return RDX_PRESENTER_INVALID_ARGUMENT;
  [presenter->core setFilter:static_cast<rdx_present::Filter>(filter)];
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_set_frame_rate_cap(rdx_presenter* presenter, uint32_t cap_fps) {
  if (!presenter) return RDX_PRESENTER_INVALID_ARGUMENT;
  [presenter->core setFrameRateCap:cap_fps];
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_set_power_saving(rdx_presenter* presenter, int32_t enabled) {
  if (!presenter) return RDX_PRESENTER_INVALID_ARGUMENT;
  [presenter->core setPowerSaving:enabled != 0];
  return RDX_PRESENTER_OK;
}

void rdx_presenter_note_input(rdx_presenter* presenter) {
  if (presenter) [presenter->core noteInput];
}

int32_t rdx_presenter_set_probe(rdx_presenter* presenter, const rdx_presenter_probe_rect* rect) {
  if (!presenter) return RDX_PRESENTER_INVALID_ARGUMENT;
  ProbeRect probe;
  if (rect && !ProbeOf(rect->x0, rect->y0, rect->x1, rect->y1, probe)) return RDX_PRESENTER_INVALID_ARGUMENT;
  [presenter->core setProbe:probe];
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_sample(rdx_presenter* presenter, uint32_t frame_id, double x0, double y0, double x1, double y1,
                             double* luma) {
  ProbeRect probe;
  if (!presenter || !luma || !ProbeOf(x0, y0, x1, y1, probe)) return RDX_PRESENTER_INVALID_ARGUMENT;
  return [presenter->core sample:frame_id probe:probe luma:luma] ? RDX_PRESENTER_OK : RDX_PRESENTER_UNAVAILABLE;
}

int32_t rdx_presenter_newest_sample(rdx_presenter* presenter, uint32_t* frame_id, double* luma, int64_t* decoded_us) {
  if (!presenter || !frame_id || !luma || !decoded_us) return RDX_PRESENTER_INVALID_ARGUMENT;
  const DirectSample sample = [presenter->core newestSample];
  if (!sample.set) return RDX_PRESENTER_UNAVAILABLE;
  *frame_id = sample.frame_id;
  *luma = sample.luma;
  *decoded_us = sample.decoded_us;
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_read_stats(rdx_presenter* presenter, rdx_presenter_stats* out_stats) {
  if (!presenter || !out_stats || out_stats->struct_size < sizeof(*out_stats)) return RDX_PRESENTER_INVALID_ARGUMENT;
  [presenter->core readStats:out_stats];
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_journal_take(rdx_presenter* presenter, rdx_presenter_journal_entry* entries, size_t capacity,
                                   size_t* count) {
  if (!presenter || !entries || !count || capacity < RDX_PRESENTER_JOURNAL_ENTRIES) return RDX_PRESENTER_INVALID_ARGUMENT;
  const std::vector<DmEntry> taken = [presenter->core takeJournal];
  for (size_t i = 0; i < taken.size(); ++i) {
    const DmEntry& e = taken[i];
    rdx_presenter_journal_entry& out = entries[i];
    out = {};
    out.frame_id = e.frame_id;
    out.key = e.key ? 1 : 0;
    out.bytes = e.bytes;
    out.width = e.width;
    out.height = e.height;
    out.capture_ms = e.capture;
    out.encoded_ms = e.encoded;
    out.sent_first_ms = e.sent_first;
    out.sent_last_ms = e.sent_last;
    out.recv_first_ms = e.recv_first;
    out.recv_last_ms = e.recv_last;
    out.complete_ms = e.complete;
    out.clock_error_ms = e.clock_error;
    out.submitted_ms = e.submitted;
    out.decoded_ms = e.decoded;
    out.presented_ms = e.presented;
    out.glass_ms = e.glass;
    out.render_ms = e.render;
    out.drawable_ms = e.drawable;
    out.gpu_done_ms = e.gpu_done;
    out.luma = e.luma;
  }
  *count = taken.size();
  return RDX_PRESENTER_OK;
}

int32_t rdx_presenter_set_decode_error_fault(rdx_presenter* presenter, uint32_t after_ms) {
  if (!presenter) return RDX_PRESENTER_INVALID_ARGUMENT;
  return [presenter->core setDecodeErrorFault:after_ms] ? RDX_PRESENTER_OK : RDX_PRESENTER_UNAVAILABLE;
}

void rdx_presenter_keep_last_frame(rdx_presenter* presenter) {
  if (presenter) [presenter->core keepLastFrame];
}

void rdx_presenter_display_refresh(rdx_presenter* presenter, int64_t refresh_us, double nominal_period_us) {
  if (presenter) [presenter->core displayRefresh:refresh_us period:nominal_period_us];
}

void rdx_presenter_display_changed(rdx_presenter* presenter, int32_t moved) {
  if (presenter) [presenter->core displayChanged:moved != 0];
}

void rdx_presenter_display_lost(rdx_presenter* presenter) {
  if (presenter) [presenter->core displayLost];
}

int32_t rdx_presenter_grab_next(rdx_presenter* presenter, uint32_t timeout_ms, rdx_presenter_grab** out_grab) {
  if (!presenter || !out_grab) return RDX_PRESENTER_INVALID_ARGUMENT;
  *out_grab = nullptr;
  return [presenter->core grab:timeout_ms into:out_grab];
}

void rdx_presenter_grab_free(rdx_presenter_grab* grab) { std::free(grab); }
