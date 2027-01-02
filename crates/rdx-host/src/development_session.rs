#[cfg(feature = "direct-audio")]
use crate::audio_feed::AudioFeed;
use crate::audio_setting::SoundSession;
use crate::clipboard_session::HostClipboard;
use crate::cursor_session::{sample_system_cursor, HostCursor};
use crate::desktop_input::{DesktopInput, Geometry};
use crate::direct_latency::{self, bottleneck_notes, stage_line, Stage};
#[cfg(feature = "public-session")]
use crate::direct_media::{development_fault, DirectSession};
use crate::direct_media::{prefer_interactive_scheduling, DirectCapture, DirectReport};
#[cfg(feature = "public-session")]
use crate::{
    direct_paths::Routes,
    direct_session::{self, CursorPoll, PeerlessHost},
    mic_setting::MicSession,
};
#[cfg(feature = "direct-audio")]
use rdx_host::media_primitives::StereoPcm10ms;
use rdx_host::media_primitives::{
    capture_pacing::SamplingRate,
    sender_wait::SenderWake,
    stage_latency::{LatencyHistogram, LatencySummary, FINE_BUCKETS_US},
};
use rdx_input::{
    viewport::{self, Viewport, ViewportPolicy},
    Action, Controller, Edge, KeyTransition, Message, Packet, ReceiveOutcome, SessionEpoch,
    MAX_PACKET_BYTES,
};
use rdx_session::{access::AccessEnd, Session};
use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

type Result<T> = std::result::Result<T, &'static str>;

#[cfg(feature = "public-session")]
mod app_window;
#[cfg(feature = "public-session")]
pub(crate) use app_window::host_apps;
mod displays;
#[cfg(feature = "public-session")]
mod stills;
#[cfg(all(test, feature = "public-session"))]
pub(crate) use displays::{
    follow_displays, DisplayCapture, DisplayWatch, NativeDisplay, NativeRepoint,
};
#[cfg(feature = "public-session")]
pub(crate) use stills::can_take_stills;

#[derive(Default)]
pub(crate) struct Shared {
    input: Mutex<InputMailbox>,
    cursor: Mutex<HostCursor>,
    input_connected: AtomicBool,
    input_closed: AtomicBool,
    #[cfg(feature = "direct-audio")]
    audio: Arc<AudioFeed>,
    authenticated: AtomicBool,
    stopping: AtomicBool,
    cleanup_confirmed: AtomicBool,
    /// Why the session was ended for its peer's access, when that is what stopped the
    /// worker's run.
    access_end: OnceLock<AccessEnd>,
    /// Wakes the main thread to apply queued input at once. Until the native wake
    /// source is attached, the 20 ms timer tick applies it.
    input_waker: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Wakes the session's loop; set before capture can start.
    sender_wake: OnceLock<SenderWake>,
    /// The rate capture samples at, which the Direct encoder's rate follows; set with the
    /// wake, before capture can start.
    sampling_rate: OnceLock<SamplingRate>,
    viewport: Mutex<HostViewport>,
    latency: Mutex<SessionLatency>,
    /// Capture runs the pixel callback for every sample, which feeds the Direct encoder and
    /// records presentations for the latency matcher.
    pixel_callback: AtomicBool,
    /// The newest sample the pixel callback saw, 0 before the first.
    newest_sample_us: AtomicI64,
    /// The Direct encoder capture feeds, and what its threads report to the media worker.
    direct: Arc<DirectCapture>,
    /// The Direct media totals of a session that could answer the capability.
    direct_report: Mutex<Option<DirectReport>>,
    /// How many Direct attempts of the session have ended. Each end ends the input lease that
    /// was granted over that attempt (the standalone Direct session design, "GRANT packet").
    lease_ends: AtomicU64,
    /// How many of those ends the main thread has revoked the lease for. Until it has
    /// caught up, no queued input is applied and no grant it made goes out.
    lease_revoked: AtomicU64,
    /// The host itself is stopping, which a session without a WebRTC peer tells its viewer.
    #[cfg(feature = "public-session")]
    host_stopping: AtomicBool,
    /// The session settled `displays` (the display-switch design, section 5).
    follows_displays: AtomicBool,
    /// What the session's loop and the main thread hand each other about displays.
    displays: Mutex<displays::DisplayMailbox>,
    /// What the session's loop and the main thread hand each other about the application window
    /// of a session that settled `app-window` (the app-stream design).
    #[cfg(feature = "public-session")]
    app_window: Mutex<app_window::AppWindowMailbox>,
    /// Whether a remote viewer's microphone is actively live on this session, for the host
    /// viewing notice and menu bar status.
    #[cfg(feature = "public-session")]
    mic_active: AtomicBool,
    /// What the session's loop, the main thread and a still's thread hand each other in a session
    /// that settled `stills` (the native-screenshot design).
    #[cfg(feature = "public-session")]
    stills: Mutex<stills::StillMailbox>,
}

/// Posts older than this when a frame arrives changed nothing visible, so the frame is
/// not their result.
const MAX_POST_TO_PRESENTATION_US: i64 = 1_000_000;
const MAX_PENDING_POSTS: usize = 32;
/// A post made less than this after a capture presentation was made while the stream was
/// active: the next capture may show anything, so it is not matched (`ambiguous_posts`).
const QUIET_BEFORE_POST_US: i64 = 50_000;

/// Host stage timestamps, in host-clock microseconds, reported once at session end.
struct SessionLatency {
    /// Applied key and button presses still waiting for a later capture.
    pending_posts: VecDeque<i64>,
    post_to_presentation: LatencyHistogram,
    unmatched_posts: u64,
    /// Posts made within QUIET_BEFORE_POST_US of a presentation, never matched.
    ambiguous_posts: u64,
    /// The newest capture presentation seen.
    latest_presentation_us: Option<i64>,
    /// From an applied press reaching the input mailbox to its post.
    recv_to_post_dm: LatencyHistogram,
    /// Capture delivery age, reported by native code just before capture release.
    delivery: Option<LatencySummary>,
    /// How long before their presentation time captures arrived, reported with the delivery
    /// age: ScreenCaptureKit stamps a frame with the time the window server shows it, which
    /// can lie ahead when the frame arrives (`capture_delivery_us` reads those as 0).
    capture_early: Option<LatencySummary>,
    /// The ScreenCaptureKit sampling rate, reported with the delivery age.
    capture_fps: Option<u32>,
    /// Where capture took the sound from (`RDX_DESKTOP_AUDIO_*`, 0 for none), reported with
    /// the delivery age; it reaches the sound lane's line as `dm_audio_source`.
    audio_source: u32,
    /// Direct media totals, appended after the other stages (docs/direct.md §11.4).
    direct: Option<DirectReport>,
    /// When Direct media started, on the host clock: bottleneck cut times count from it.
    direct_started_us: Option<i64>,
}

impl Default for SessionLatency {
    fn default() -> Self {
        Self {
            pending_posts: VecDeque::new(),
            post_to_presentation: LatencyHistogram::default(),
            unmatched_posts: 0,
            ambiguous_posts: 0,
            latest_presentation_us: None,
            recv_to_post_dm: LatencyHistogram::new(FINE_BUCKETS_US),
            delivery: None,
            capture_early: None,
            capture_fps: None,
            audio_source: 0,
            direct: None,
            direct_started_us: None,
        }
    }
}

impl SessionLatency {
    /// An applied press that reached the input mailbox at `arrived_us` and was posted at
    /// `posted_us`, both on the host clock.
    fn applied_press(&mut self, arrived_us: i64, posted_us: i64) {
        self.recv_to_post_dm.record(posted_us - arrived_us);
        self.posted(posted_us);
    }

    fn posted(&mut self, at_us: i64) {
        if self
            .latest_presentation_us
            .is_some_and(|presented| at_us - presented < QUIET_BEFORE_POST_US)
        {
            self.ambiguous_posts += 1;
            return;
        }
        if self.pending_posts.len() == MAX_PENDING_POSTS {
            self.pending_posts.pop_front();
            self.unmatched_posts += 1;
        }
        self.pending_posts.push_back(at_us);
    }

    /// Matches every earlier post to the first capture presented after it. Capture delivers
    /// a frame after its presentation, so a frame presented just before a pending post can
    /// arrive after it: that post was made while the stream was active and is ambiguous.
    fn presented(&mut self, presentation_us: i64) {
        self.latest_presentation_us = Some(
            self.latest_presentation_us
                .unwrap_or(presentation_us)
                .max(presentation_us),
        );
        while let Some(&posted) = self.pending_posts.front() {
            if posted >= presentation_us {
                break;
            }
            self.pending_posts.pop_front();
            let latency = presentation_us - posted;
            if latency > MAX_POST_TO_PRESENTATION_US {
                self.unmatched_posts += 1;
            } else {
                self.post_to_presentation.record(latency);
            }
        }
        let before = self.pending_posts.len();
        self.pending_posts
            .retain(|posted| posted - presentation_us >= QUIET_BEFORE_POST_US);
        self.ambiguous_posts += (before - self.pending_posts.len()) as u64;
    }

    /// The host stages after capture delivery, in log order.
    fn stages(&self) -> Vec<(&'static str, Stage)> {
        let mut stages = vec![
            ("ambiguous_posts", Stage::Scalar(self.ambiguous_posts)),
            (
                "input_recv_to_post_dm_us",
                Stage::Group(self.recv_to_post_dm.summary()),
            ),
        ];
        if let Some(fps) = self.capture_fps {
            stages.push(("capture_fps", Stage::Scalar(fps.into())));
        }
        if let Some(early) = self.capture_early {
            stages.push(("capture_early_us", Stage::Group(early)));
        }
        stages
    }

    /// The Direct media lines, when this host could answer the capability: today's `dm_`
    /// stages, then the forced key frames by source (docs/direct.md §11.4), then, in a
    /// session that settled `quality`, the quality policy's totals, and in one that ran a
    /// sound lane, its totals.
    fn direct_lines(&self) -> Vec<String> {
        self.direct
            .as_ref()
            .map_or_else(Vec::new, direct_latency::lines)
    }

    /// Writes the numbers-only os_log lines: the Direct media lines first, then today's
    /// line with the host stages, back to back so a reader merges them. They are separate
    /// lines because os_log truncates a message beyond about 1 KB. Each bottleneck cut then
    /// gets a note in category `direct_media`.
    fn log(&self) {
        for line in self.direct_lines() {
            if let Ok(line) = std::ffi::CString::new(line) {
                unsafe { rdx_video_log_latency_stages(line.as_ptr()) };
            }
        }
        let delivery = self.delivery.unwrap_or_default();
        let input = self.post_to_presentation.summary();
        if let Ok(stages) = std::ffi::CString::new(stage_line(&self.stages())) {
            unsafe {
                rdx_video_log_latency(&delivery, &input, self.unmatched_posts, stages.as_ptr())
            };
        }
        let Some(direct) = &self.direct else {
            return;
        };
        for note in bottleneck_notes(direct, self.direct_started_us.unwrap_or(0)) {
            if let Ok(note) = std::ffi::CString::new(note) {
                unsafe { rdx_video_log_direct_media(note.as_ptr()) };
            }
        }
    }
}

/// Key presses and button presses usually change the screen; releases and moves often do not.
fn is_press(bytes: &[u8]) -> bool {
    matches!(
        Packet::decode(bytes).map(|packet| packet.message()),
        Ok(Message::Input(
            Action::Key {
                transition: KeyTransition::Down | KeyTransition::Repeat,
                ..
            } | Action::Button {
                edge: Edge::Down,
                ..
            }
        ))
    )
}

/// The viewer's display-area requests, applied by the main thread's timer tick.
#[derive(Default)]
struct HostViewport {
    /// The viewer's first offer carried the capability, so answers advertise it.
    negotiated: bool,
    policy: ViewportPolicy,
    origin: Option<std::time::Instant>,
    /// The session settled `quality`: the viewer's box is composed with the quality scale
    /// before the policy takes it, and what the main thread applies is reported.
    quality: bool,
    composition: Composition,
}

/// The quality scale's part in the capture box (quality controls, "Host actuators", macOS
/// "Size"), in a session that settled `quality`.
#[derive(Default)]
struct Composition {
    /// The viewer's newest box, before the scale; None for native.
    requested: Option<Viewport>,
    /// The newest SetQuality's long edge in permille of native; None for 1000.
    scale_permille: Option<u16>,
    /// The display's native pixels, from the main thread's geometry.
    native: Option<(u32, u32)>,
    /// The composed box the policy was last asked for, with the viewer's box it came from.
    asked: Option<(Viewport, Viewport)>,
    /// The viewer's box and the composed box the main thread last applied.
    applied: Option<(Viewport, Viewport)>,
    /// What capture runs at since the newest change, for the controller.
    report: Option<rdx_direct_media::host::Capture>,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CaptureSize {
    width: u32,
    height: u32,
}

/// `rdx_capture_quality_plan` (`desktop_capture_size.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct QualityPlan {
    boxed: CaptureSize,
    fit: CaptureSize,
    capture: CaptureSize,
}

extern "C" {
    fn rdx_desktop_capture_quality_plan(
        native_width: u32,
        native_height: u32,
        box_width: u32,
        box_height: u32,
        long_edge_permille: u32,
        plan: *mut QualityPlan,
    ) -> i32;
}

/// What a session's capture makes of the viewer's box `requested` under the quality scale on
/// a display of `native` pixels: the box to give capture, native fitted into `requested`
/// alone, and what is captured. None when the fit fails.
fn quality_plan(native: (u32, u32), requested: Viewport, permille: u16) -> Option<QualityPlan> {
    let (width, height) = requested.edges();
    let mut plan = QualityPlan::default();
    // SAFETY: `plan` is a valid out pointer for the call, which keeps no reference to it.
    let status = unsafe {
        rdx_desktop_capture_quality_plan(
            native.0,
            native.1,
            width.into(),
            height.into(),
            permille.into(),
            &mut plan,
        )
    };
    (status == 1).then_some(plan)
}

/// A box of capture as the viewport the policy applies, 0 x 0 being native.
fn as_viewport(size: CaptureSize) -> Option<Viewport> {
    Some(match (size.width, size.height) {
        (0, 0) => Viewport::Native,
        (width, height) => Viewport::Pixels {
            width: u16::try_from(width).ok()?,
            height: u16::try_from(height).ok()?,
        },
    })
}

impl Composition {
    /// The composed box for the policy, with the viewer's box it came from: the viewer's
    /// own box until the display is known, or when the composition fails.
    fn compose(&self) -> (Viewport, Viewport) {
        let requested = self.requested.unwrap_or(Viewport::Native);
        let permille = self.scale_permille.unwrap_or(1000);
        let composed = self
            .native
            .and_then(|native| quality_plan(native, requested, permille))
            .and_then(|plan| as_viewport(plan.boxed));
        (composed.unwrap_or(requested), requested)
    }

    /// The main thread applied `composed`: what capture runs at becomes the report.
    fn applied(&mut self, composed: Viewport) {
        let requested = match self.asked {
            Some((asked, requested)) if asked == composed => requested,
            _ => composed,
        };
        self.applied = Some((requested, composed));
        self.publish();
    }

    /// Reports the capture of the box applied last, or of native before any, on the display
    /// as it is now. Nothing until the display is known.
    fn publish(&mut self) {
        let Some(native) = self.native else {
            return;
        };
        let (requested, composed) = self.applied.unwrap_or((Viewport::Native, Viewport::Native));
        let fit = quality_plan(native, requested, 1000).map(|plan| plan.fit);
        let captured = quality_plan(native, composed, 1000).map(|plan| plan.capture);
        let (Some(fit), Some(captured)) = (fit, captured) else {
            return;
        };
        self.report = Some(rdx_direct_media::host::Capture {
            native_width: native.0,
            native_height: native.1,
            fit_width: fit.width,
            fit_height: fit.height,
            width: captured.width,
            height: captured.height,
            rate_hz: 0,
        });
    }
}

impl HostViewport {
    /// Asks the policy for the viewer's box composed with the quality scale, unless that is
    /// the box asked last: capture starts at native, which nobody asked for. A new viewer's
    /// box, or a scale, that composes to the box in force changes no capture, only its fit,
    /// which is reported, and withdraws a box that still waits to be applied.
    fn ask(&mut self) {
        let (composed, requested) = self.composition.compose();
        let current = self
            .composition
            .asked
            .map_or(Viewport::Native, |(asked, _)| asked);
        self.composition.asked = Some((composed, requested));
        let in_force = self
            .composition
            .applied
            .map_or(Viewport::Native, |(_, boxed)| boxed);
        if composed == in_force {
            // A different box still waiting is withdrawn, and the fit is the new window's.
            if current != in_force {
                let now = self.now();
                self.policy.request(composed, now);
            }
            self.composition.applied(composed);
        } else if composed != current {
            let now = self.now();
            self.policy.request(composed, now);
        }
    }

    /// The display's native pixels as the main thread sees them; returns whether a report
    /// waits. A new display reports its capture at the box in force, then asks for the box
    /// its scale composes.
    fn note_display(&mut self, width: u32, height: u32) -> bool {
        if !self.quality || width < 2 || height < 2 {
            return false;
        }
        if self.composition.native == Some((width, height)) {
            return false;
        }
        self.composition.native = Some((width, height));
        self.composition.publish();
        self.ask();
        self.composition.report.is_some()
    }

    fn now(&mut self) -> Duration {
        self.origin
            .get_or_insert_with(std::time::Instant::now)
            .elapsed()
    }

    /// Consumes a viewport packet from a viewer that negotiated the capability. Everything
    /// else, including such a packet from any other viewer, belongs to the next consumer.
    fn intercept(&mut self, bytes: &[u8]) -> Result<bool> {
        if !self.negotiated {
            return Ok(false);
        }
        match viewport::decode(bytes) {
            None => Ok(false),
            Some(Ok(requested)) if self.quality => {
                self.composition.requested = Some(requested);
                self.ask();
                Ok(true)
            }
            Some(Ok(requested)) => {
                let now = self.now();
                self.policy.request(requested, now);
                Ok(true)
            }
            Some(Err(_)) => Err("viewport_invalid"),
        }
    }

    fn due(&mut self) -> Option<Viewport> {
        let now = self.now();
        let due = self.policy.due(now)?;
        if self.quality {
            self.composition.applied(due);
        }
        Some(due)
    }
}

impl Shared {
    fn wake_sender(&self) {
        if let Some(wake) = self.sender_wake.get() {
            wake.wake();
        }
    }

    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        #[cfg(feature = "public-session")]
        self.mic_active.store(false, Ordering::Release);
        self.close_input();
        self.cursor().stop();
        #[cfg(feature = "direct-audio")]
        self.audio.close();
        self.wake_sender();
    }

    fn direct_report(&self) -> Option<DirectReport> {
        self.direct_report
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Queues a captured block for the session's sound lane. The feed wakes the lane alone:
    /// the loop takes no sound, and waking it each 10 ms would only cost it turns.
    #[cfg(feature = "direct-audio")]
    pub(crate) fn publish_audio(&self, block: StereoPcm10ms) -> Result<()> {
        self.audio.publish(block).map(drop)
    }

    /// The session's sound, for its Direct audio lane.
    #[cfg(feature = "direct-audio")]
    pub(crate) fn audio_feed(&self) -> Arc<AudioFeed> {
        Arc::clone(&self.audio)
    }

    /// Queues an input grant for the viewer; the media worker sends it.
    fn offer_grant(&self, grant: [u8; 24]) {
        let mut input = self.input.lock().unwrap_or_else(|error| error.into_inner());
        if self.input_closed.load(Ordering::Acquire) {
            return;
        }
        input.grant = Some(grant);
        #[cfg(feature = "public-session")]
        {
            input.grant_lease = self.lease_revoked.load(Ordering::Acquire);
        }
        drop(input);
        self.wake_sender();
    }

    /// Samples the cursor when due; a new shape wakes the media worker to send it.
    /// Returns whether capture should draw the cursor.
    fn tick_cursor(
        &self,
        sample: impl FnOnce(Option<u64>) -> crate::cursor_session::Sample,
    ) -> bool {
        let mut changed = false;
        let draws = self.cursor().tick(|known| {
            let sampled = sample(known);
            changed = sampled.is_some();
            sampled
        });
        if changed {
            self.wake_sender();
        }
        draws
    }

    fn viewport(&self) -> std::sync::MutexGuard<'_, HostViewport> {
        self.viewport
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The main thread's viewport step: the box to give capture now, if any. In a session
    /// that settled `quality` the capture it makes is reported to the media worker from
    /// here, when the main thread applies it and not before.
    pub(crate) fn viewport_due(&self) -> Option<Viewport> {
        let mut viewport = self.viewport();
        let due = viewport.due();
        let has_report = viewport.composition.report.is_some();
        drop(viewport);
        if due.is_some() && has_report {
            self.wake_sender();
        }
        due
    }

    /// The display's native pixels, from the main thread's geometry at each tick.
    pub(crate) fn note_display(&self, width: u32, height: u32) {
        let has_report = self.viewport().note_display(width, height);
        if has_report {
            self.wake_sender();
        }
    }

    fn latency(&self) -> std::sync::MutexGuard<'_, SessionLatency> {
        self.latency
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn cursor(&self) -> std::sync::MutexGuard<'_, HostCursor> {
        self.cursor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// The most queued input packets one drain applies.
const INPUT_DRAIN_LIMIT: usize = 32;
/// Queued dm-lane packets at which the Direct media input sink applies backpressure
/// (docs/direct.md §10.4). They never end the session.
const DM_INPUT_QUEUE_CAPACITY: usize = 24;
const RDXI_TYPE_OFFSET: usize = 5;
const RDXI_TYPE_HEARTBEAT: u8 = 2;
const POLL_BIT_AUTHENTICATED: u32 = 1;
const POLL_BIT_STOPPED: u32 = 2;
const POLL_BIT_WORKER_FINISHED: u32 = 4;
const POLL_BIT_HEVC_444: u32 = 8;

/// One input packet of the dm lane (docs/direct.md §10).
struct QueuedInput {
    /// True for Move and Heartbeat, which a newer one may replace.
    latest: bool,
    bytes: Vec<u8>,
    /// When the packet reached the mailbox, on the host clock. A coalesced entry keeps
    /// the stamp of the entry it replaced.
    arrived_us: i64,
}

/// Input packets of the dm lane in arrival order.
#[derive(Default)]
struct InputMailbox {
    incoming: VecDeque<QueuedInput>,
    grant: Option<[u8; 24]>,
    /// How many lease ends the main thread had revoked for when it made `grant`.
    #[cfg(feature = "public-session")]
    grant_lease: u64,
}

impl InputMailbox {
    /// Queues a dm-lane packet, coalescing a latest one into a latest entry at the tail.
    /// Returns false, and queues nothing, at the dm limit.
    fn push_dm(&mut self, bytes: &[u8], latest: bool) -> bool {
        if let Some(tail) = self.incoming.back_mut() {
            if latest && tail.latest {
                if bytes.get(RDXI_TYPE_OFFSET) != Some(&RDXI_TYPE_HEARTBEAT) {
                    tail.bytes = bytes.to_vec();
                }
                return true;
            }
        }
        if self.incoming.len() == DM_INPUT_QUEUE_CAPACITY {
            return false;
        }
        self.incoming.push_back(QueuedInput {
            latest,
            bytes: bytes.to_vec(),
            arrived_us: unsafe { rdx_desktop_host_time_us() },
        });
        true
    }

    fn pop(&mut self) -> Option<QueuedInput> {
        self.incoming.pop_front()
    }

    fn clear(&mut self) {
        self.incoming.clear();
    }
}

impl Shared {
    fn wake_input(&self) {
        if let Some(wake) = self.input_waker.get() {
            wake();
        }
    }

    /// Ends the input lease: what is queued is dropped, the grant that waits is never sent,
    /// and the main thread is woken to revoke the lease, which releases every held key and
    /// button and starts a new epoch. Nothing is applied and no grant goes out until it has.
    fn end_lease(&self) {
        let mut input = self.input.lock().unwrap_or_else(|error| error.into_inner());
        input.clear();
        input.grant = None;
        self.lease_ends.fetch_add(1, Ordering::AcqRel);
        drop(input);
        self.wake_input();
    }

    fn close_input(&self) {
        self.input_closed.store(true, Ordering::Release);
        self.input_connected.store(false, Ordering::Release);
        let mut input = self.input.lock().unwrap_or_else(|error| error.into_inner());
        input.clear();
        input.grant = None;
    }

    /// The Direct media input sink (docs/direct.md §10.4): queues a dm-lane packet for the
    /// main thread. Returns false only at the dm limit; never ends the session. With input
    /// closed the packet is accepted and dropped.
    fn forward_dm(&self, bytes: &[u8], latest: bool) -> bool {
        let mut input = self.input.lock().unwrap_or_else(|error| error.into_inner());
        if self.input_closed.load(Ordering::Acquire) || bytes.len() > MAX_PACKET_BYTES {
            return true;
        }
        if !input.push_dm(bytes, latest) {
            return false;
        }
        drop(input);
        self.wake_input();
        true
    }
}

/// What the loop of a session without a WebRTC peer (`direct_session.rs`) asks of the session's
/// shared state. Input is connected from an attempt's `StartCapture` to its `StopCapture`.
#[cfg(feature = "public-session")]
impl Shared {
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    pub(crate) fn is_host_stopping(&self) -> bool {
        self.host_stopping.load(Ordering::Acquire)
    }

    /// The host itself is stopping, which is why this session is about to be stopped.
    pub(crate) fn note_host_stopping(&self) {
        self.host_stopping.store(true, Ordering::Release);
    }

    /// Takes what admission settled for a session without a WebRTC peer: viewport requests,
    /// the cursor relay and the input lane. A session that shares the desktop for viewing
    /// only has no input lane or lease.
    #[cfg(test)]
    pub(crate) fn settle_direct_features(
        self: &Arc<Self>,
        features: &rdx_session::Features,
    ) -> Option<Arc<dyn rdx_direct_media::host::HostInputSink>> {
        self.settle_direct_features_with_policy(
            features,
            rdx_host::tailscale_policy::SessionPolicy::unrestricted(),
        )
    }

    pub(crate) fn settle_direct_features_with_policy(
        self: &Arc<Self>,
        features: &rdx_session::Features,
        policy: rdx_host::tailscale_policy::SessionPolicy,
    ) -> Option<Arc<dyn rdx_direct_media::host::HostInputSink>> {
        let mut viewport = self.viewport();
        viewport.negotiated = features.contains(rdx_session::FEATURE_VIEWPORT);
        viewport.quality = features.contains(rdx_session::FEATURE_QUALITY);
        drop(viewport);
        let follows_displays = features.contains(rdx_session::FEATURE_DISPLAYS);
        self.follows_displays
            .store(follows_displays, Ordering::Release);
        self.settle_app_window(features.contains(rdx_session::FEATURE_APP_WINDOW));
        self.settle_stills(
            policy.should_enable_stills(features.contains(rdx_session::FEATURE_STILLS)),
        );
        if !features.contains(rdx_session::FEATURE_INPUT) || !policy.allows_input() {
            self.close_input();
        }
        (!self.input_closed.load(Ordering::Acquire)).then(|| {
            Arc::new(DmInput(Arc::clone(self))) as Arc<dyn rdx_direct_media::host::HostInputSink>
        })
    }

    pub(crate) fn attach_direct_wake(&self, wake: SenderWake) {
        let _ = self.sender_wake.set(wake);
    }

    /// SetQuality's long edge, in permille of native: the main thread applies the box it
    /// composes with the viewer's through the viewport policy.
    pub(crate) fn set_quality_scale(&self, long_edge_permille: u16) {
        let mut viewport = self.viewport();
        if !viewport.quality || viewport.composition.scale_permille == Some(long_edge_permille) {
            return;
        }
        viewport.composition.scale_permille = Some(long_edge_permille);
        viewport.ask();
    }

    /// The capture as the main thread applied it since the last call, for
    /// `HostController::set_capture`, at the sampling rate in force.
    pub(crate) fn take_quality_capture(&self) -> Option<rdx_direct_media::host::Capture> {
        let report = self.viewport().composition.report.take()?;
        Some(rdx_direct_media::host::Capture {
            rate_hz: self.sampling_fps(),
            ..report
        })
    }

    pub(crate) fn sampling_fps(&self) -> u32 {
        self.sampling_rate.get().map_or(0, SamplingRate::get)
    }

    /// Whether capture delivered a sample for the Direct encoder.
    fn has_captured(&self) -> bool {
        self.newest_sample_us.load(Ordering::Acquire) != 0
    }

    /// A Direct attempt validated its source: input may be taken. The session keeps one
    /// input controller from here on.
    pub(crate) fn direct_attempt_started(&self) {
        if !self.input_closed.load(Ordering::Acquire) {
            self.input_connected.store(true, Ordering::Release);
        }
    }

    /// A Direct attempt that had validated ended, whatever ended it. Control is no longer
    /// connected, and its lease ends with it: what it left queued is dropped, the grant that
    /// waits is never sent, and the main thread is woken to revoke the lease, which releases
    /// every held key and button and starts a new epoch. Nothing is applied and no grant
    /// goes out until it has. The input controller, once made, stays: its epochs only rise.
    pub(crate) fn direct_attempt_ended(&self) {
        self.input_connected.store(false, Ordering::Release);
        self.end_lease();
    }

    /// The grant to send over UDP: the newest the main thread made, unless an attempt has
    /// ended since it was made.
    pub(crate) fn take_direct_grant(&self) -> Option<[u8; 24]> {
        let mut input = self.input.lock().unwrap_or_else(|error| error.into_inner());
        if self.input_closed.load(Ordering::Acquire) {
            return None;
        }
        let grant = input.grant.take()?;
        (input.grant_lease == self.lease_ends.load(Ordering::Acquire)).then_some(grant)
    }

    /// The main thread samples with this lock held. The peerless loop never waits for it.
    pub(crate) fn direct_cursor(&self, mode: Option<&[u8]>) -> Result<Option<CursorPoll>> {
        let mut cursor = match self.cursor.try_lock() {
            Ok(cursor) => cursor,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
        };
        cursor.viewer_support(true);
        cursor.connection_changed(true);
        if let Some(mode) = mode {
            if !cursor.intercept(mode)? {
                return Err("control_unexpected");
            }
        }
        Ok(Some(CursorPoll {
            message: cursor.next_message(),
            within: cursor.poll_within(),
        }))
    }

    /// One reliable RDXI message of the viewer, as the session's `control` signal carried
    /// it. The session carries only kinds both ends settled on, so anything this host has
    /// no use for ends the session, as a malformed one does.
    pub(crate) fn receive_direct_control(&self, message: &[u8]) -> Result<()> {
        if self.viewport().intercept(message)? {
            Ok(())
        } else {
            Err("control_unexpected")
        }
    }
}

/// The macOS host's side of the peerless loop's seam: each method is the one above of the
/// same name.
#[cfg(feature = "public-session")]
impl PeerlessHost for Shared {
    fn attach_direct_wake(&self, wake: SenderWake) {
        Shared::attach_direct_wake(self, wake);
    }

    #[cfg(feature = "direct-audio")]
    fn audio_feed(&self) -> Arc<AudioFeed> {
        Shared::audio_feed(self)
    }

    fn is_stopping(&self) -> bool {
        Shared::is_stopping(self)
    }

    fn is_host_stopping(&self) -> bool {
        Shared::is_host_stopping(self)
    }

    fn take_quality_capture(&self) -> Option<rdx_direct_media::host::Capture> {
        Shared::take_quality_capture(self)
    }

    fn sampling_fps(&self) -> u32 {
        Shared::sampling_fps(self)
    }

    fn set_quality_scale(&self, long_edge_permille: u16) {
        Shared::set_quality_scale(self, long_edge_permille);
    }

    fn direct_attempt_started(&self) {
        Shared::direct_attempt_started(self);
    }

    fn direct_attempt_ended(&self) {
        Shared::direct_attempt_ended(self);
    }

    fn take_direct_grant(&self) -> Option<[u8; 24]> {
        Shared::take_direct_grant(self)
    }

    fn direct_cursor(&self, mode: Option<&[u8]>) -> Result<Option<CursorPoll>> {
        Shared::direct_cursor(self, mode)
    }

    fn receive_direct_control(&self, message: &[u8]) -> Result<()> {
        Shared::receive_direct_control(self, message)
    }

    fn displays(&self) -> Option<&dyn rdx_host::display_switch::DisplayPlatform> {
        self.follows_displays()
            .then_some(self as &dyn rdx_host::display_switch::DisplayPlatform)
    }

    fn app_window(&self) -> Option<&dyn rdx_host::app_window::AppWindowPlatform> {
        self.shows_app_window()
            .then_some(self as &dyn rdx_host::app_window::AppWindowPlatform)
    }

    fn stills(&self) -> Option<&dyn rdx_host::stills::StillPlatform> {
        self.takes_stills()
            .then_some(self as &dyn rdx_host::stills::StillPlatform)
    }

    fn set_mic_active(&self, active: bool) {
        self.mic_active.store(active, Ordering::Release);
    }
}

/// The Direct media input sink: dm-lane packets join the session's input mailbox.
struct DmInput(Arc<Shared>);

impl rdx_direct_media::host::HostInputSink for DmInput {
    fn forward(&self, rdxi: &[u8], latest: bool) -> bool {
        self.0.forward_dm(rdxi, latest)
    }
}

fn new_input_epoch() -> Result<SessionEpoch> {
    let mut bytes = [0; 8];
    getrandom::getrandom(&mut bytes).map_err(|_| "input_epoch_generation_failed")?;
    SessionEpoch::new(u64::from_ne_bytes(bytes)).ok_or("input_epoch_generation_failed")
}

enum MainInput {
    Waiting,
    Active {
        controller: Box<Controller<DesktopInput>>,
        started: std::time::Instant,
        revision: u64,
    },
    Closed {
        cleanup_uncertain: bool,
    },
}

impl MainInput {
    fn close(&mut self) -> bool {
        let uncertain = match self {
            Self::Active { controller, .. } => {
                let failed = controller.close().is_err();
                failed || controller.cleanup_uncertain()
            }
            Self::Closed { cleanup_uncertain } => *cleanup_uncertain,
            _ => false,
        };
        *self = Self::Closed {
            cleanup_uncertain: uncertain,
        };
        uncertain
    }

    /// A host whose input cannot be made (no Accessibility permission) ends the session.
    fn tick(&mut self, shared: &Shared, geometry: Option<&Geometry>) -> Result<()> {
        if shared.stopping.load(Ordering::Acquire) || shared.input_closed.load(Ordering::Acquire) {
            return if self.close() {
                Err("input_cleanup_uncertain")
            } else {
                Ok(())
            };
        }
        if matches!(self, Self::Waiting) && shared.input_connected.load(Ordering::Acquire) {
            if let Some(geometry) = geometry {
                *self = match DesktopInput::new(geometry)? {
                    Some(sink) => Self::Active {
                        controller: Box::new(Controller::new(new_input_epoch()?, sink)),
                        started: std::time::Instant::now(),
                        revision: geometry.revision,
                    },
                    None => return Err("input_permission_required"),
                };
            }
        }
        let Self::Active {
            controller,
            started,
            revision,
        } = self
        else {
            shared
                .input
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clear();
            return Ok(());
        };
        if geometry.is_none_or(|geometry| geometry.revision != *revision) {
            return hold_input(controller, *started, shared);
        }
        DesktopInput::preflight()?;
        tick_input(controller, *started, shared)
    }

    /// Applies queued input between timer ticks. Grants, expiry, cursor sampling and
    /// state changes stay on the tick, which also handles input that is not yet active.
    fn drain(&mut self, shared: &Shared, geometry: Option<&Geometry>) -> Result<()> {
        let Self::Active {
            controller,
            started,
            revision,
        } = self
        else {
            return Ok(());
        };
        if shared.stopping.load(Ordering::Acquire) || shared.input_closed.load(Ordering::Acquire) {
            return Ok(());
        }
        if geometry.is_none_or(|geometry| geometry.revision != *revision) {
            return hold_input(controller, *started, shared);
        }
        DesktopInput::preflight()?;
        revoke_ended_leases(controller, *started, shared)?;
        deliver_queued(controller, *started, shared)
    }

    /// Points input at the display capture now shows (the display-switch design, section 5,
    /// step 5). Input that is not active yet is made with that display's geometry.
    fn rebind(&mut self, shared: &Shared, geometry: &Geometry) -> Result<()> {
        let Self::Active {
            controller,
            started,
            revision,
        } = self
        else {
            return Ok(());
        };
        rebind_input(controller, *started, shared, geometry)?;
        *revision = geometry.revision;
        Ok(())
    }
}

/// Input while capture's geometry is absent or of another revision than input's. Without
/// `displays` the display changed under the session, which ends it. A session that follows
/// displays holds input instead: a switch or a change of the display is under way, and the
/// display turn points input at the new geometry once capture shows it. Meanwhile an ended
/// lease is revoked, which releases on the old geometry, and nothing queued is applied.
fn hold_input<S: rdx_input::InputSink>(
    controller: &mut Controller<S>,
    started: std::time::Instant,
    shared: &Shared,
) -> Result<()> {
    if !shared.follows_displays() {
        return Err("input_display_changed");
    }
    revoke_ended_leases(controller, started, shared)?;
    shared
        .input
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    Ok(())
}

/// Points the controller's sink at `geometry` once the lease that ended for the switch is
/// revoked. A lease armed meanwhile refuses it: the sink never changes under held input.
pub(crate) fn rebind_input<S: rdx_input::InputSink + crate::desktop_input::Rebind>(
    controller: &mut Controller<S>,
    started: std::time::Instant,
    shared: &Shared,
    geometry: &Geometry,
) -> Result<()> {
    revoke_ended_leases(controller, started, shared)?;
    controller
        .sink_mut()
        .ok_or("input_rebind_armed")?
        .rebind(geometry)
}

/// Ends the lease when a Direct attempt of a session without a WebRTC peer ended since the
/// lease was last ended: every held key and button is released and a new epoch starts, so
/// nothing stamped under the old one applies any more. One revocation covers every end
/// that came before it.
fn revoke_ended_leases<S: rdx_input::InputSink>(
    controller: &mut Controller<S>,
    started: std::time::Instant,
    shared: &Shared,
) -> Result<()> {
    let ends = shared.lease_ends.load(Ordering::Acquire);
    if shared.lease_revoked.load(Ordering::Acquire) == ends {
        return Ok(());
    }
    controller
        .revoke_lease(started.elapsed())
        .map_err(|_| "input_revoke_failed")?;
    shared.lease_revoked.store(ends, Ordering::Release);
    Ok(())
}

/// One timer tick of an active input: ends a lease whose Direct attempt ended, offers the
/// grant that is due and applies what is queued.
pub(crate) fn tick_input<S: rdx_input::InputSink>(
    controller: &mut Controller<S>,
    started: std::time::Instant,
    shared: &Shared,
) -> Result<()> {
    revoke_ended_leases(controller, started, shared)?;
    if let Some(grant) = controller
        .tick(started.elapsed())
        .map_err(|_| "input_tick_failed")?
    {
        shared.offer_grant(grant.encode());
    }
    deliver_queued(controller, started, shared)
}

fn deliver_queued<S: rdx_input::InputSink>(
    controller: &mut Controller<S>,
    started: std::time::Instant,
    shared: &Shared,
) -> Result<()> {
    // The lock orders each post against out-of-band revocation, with at most 32 posts per call.
    for _ in 0..INPUT_DRAIN_LIMIT {
        let mut input = shared
            .input
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if shared.input_closed.load(Ordering::Acquire) || shared.stopping.load(Ordering::Acquire) {
            break;
        }
        // An attempt ended and its lease is not revoked yet: what arrives meanwhile waits.
        let ends = shared.lease_ends.load(Ordering::Acquire);
        if shared.lease_revoked.load(Ordering::Acquire) != ends {
            break;
        }
        let Some(entry) = input.pop() else {
            break;
        };
        let outcome = controller
            .receive(&entry.bytes, started.elapsed())
            .map_err(|_| "input_receive_failed")?;
        if outcome == ReceiveOutcome::Applied && is_press(&entry.bytes) {
            let posted_us = unsafe { rdx_desktop_host_time_us() };
            shared.latency().applied_press(entry.arrived_us, posted_us);
        }
    }
    Ok(())
}

/// Runs `drain` unless the timer tick is using the input; its packets then wait for the tick.
fn when_input_idle(
    input: &RefCell<MainInput>,
    drain: impl FnOnce(&mut MainInput) -> Result<()>,
) -> Result<()> {
    match input.try_borrow_mut() {
        Ok(mut input) => drain(&mut input),
        Err(_) => Ok(()),
    }
}

struct Context {
    shared: Arc<Shared>,
    worker: JoinHandle<Result<()>>,
    input: RefCell<MainInput>,
    input_failure: RefCell<Option<&'static str>>,
    /// What the main thread knows of the displays, in a session that follows them.
    displays: RefCell<displays::DisplayWatch>,
    /// The highest rate capture samples a display at (`MAX_EXPECTED_FPS`).
    library_max_fps: u32,
}

extern "C" {
    fn rdx_video_input_wake_signal(wake: *mut c_void);
    fn rdx_video_log_latency(
        delivery: *const LatencySummary,
        input: *const LatencySummary,
        unmatched_inputs: u64,
        stages: *const std::ffi::c_char,
    );
    fn rdx_video_log_latency_stages(stages: *const std::ffi::c_char);
    fn rdx_video_log_direct_media(note: *const std::ffi::c_char);
    fn rdx_desktop_host_time_us() -> i64;
    fn rdx_video_input_wake_release(wake: *mut c_void);
}

/// A +1 retained native wake source. Signalling and releasing are thread-safe, and
/// signalling after the main thread invalidated the source does nothing.
struct NativeWake(*mut c_void);

// SAFETY: CFRunLoopSourceSignal, CFRunLoopWakeUp and CFRelease may be called from any thread.
unsafe impl Send for NativeWake {}
unsafe impl Sync for NativeWake {}

impl NativeWake {
    fn signal(&self) {
        unsafe { rdx_video_input_wake_signal(self.0) }
    }
}

impl Drop for NativeWake {
    fn drop(&mut self) {
        unsafe { rdx_video_input_wake_release(self.0) }
    }
}

extern "C" fn attach_input_wake(context: *mut c_void, wake: *mut c_void) {
    let context = unsafe { &*context.cast::<Context>() };
    if wake.is_null() {
        return;
    }
    let wake = NativeWake(wake);
    // A second attachment is released immediately; the first one stays in use.
    let _ = context
        .shared
        .input_waker
        .set(Box::new(move || wake.signal()));
}

extern "C" fn poll(context: *mut c_void) -> u32 {
    // The main function retains this context until capture has drained and the worker exits.
    let context = unsafe { &*context.cast::<Context>() };
    let mut state = 0;
    // A session that shows one application's window starts capture only once the application
    // was handed to the native session.
    #[cfg(feature = "public-session")]
    let holds_capture = context.shared.holds_capture_for_app();
    #[cfg(not(feature = "public-session"))]
    let holds_capture = false;
    if context.shared.authenticated.load(Ordering::Acquire) && !holds_capture {
        state |= POLL_BIT_AUTHENTICATED;
    }
    if context.shared.stopping.load(Ordering::Acquire) {
        state |= POLL_BIT_STOPPED;
    }
    if context.worker.is_finished() {
        state |= POLL_BIT_WORKER_FINISHED;
    }
    if context.shared.direct.is_hevc_444() {
        state |= POLL_BIT_HEVC_444;
    }
    state
}

extern "C" fn stop(context: *mut c_void) {
    let context = unsafe { &*context.cast::<Context>() };
    context.shared.stop();
    if context.input.borrow_mut().close() {
        *context.input_failure.borrow_mut() = Some("input_cleanup_uncertain");
    }
}

extern "C" fn input_tick(
    context: *mut c_void,
    geometry: *const Geometry,
    draw_cursor: *mut i32,
) -> u32 {
    let context = unsafe { &*context.cast::<Context>() };
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the native caller passes a geometry that outlives this call, or none.
        if let Some(geometry) = unsafe { geometry.as_ref() } {
            let (width, height) = geometry.pixels();
            context.shared.note_display(width, height);
        }
        let draws = context.shared.tick_cursor(sample_system_cursor);
        // The native caller passes a writable flag that outlives this call.
        if let Some(flag) = unsafe { draw_cursor.as_mut() } {
            *flag = i32::from(draws);
        }
        context
            .input
            .borrow_mut()
            .tick(&context.shared, unsafe { geometry.as_ref() })
    }));
    finish_input_callback(context, result)
}

extern "C" fn input_drain(context: *mut c_void, geometry: *const Geometry) -> u32 {
    // Native invalidates the wake source before this context can be freed.
    let context = unsafe { &*context.cast::<Context>() };
    let result = catch_unwind(AssertUnwindSafe(|| {
        when_input_idle(&context.input, |input| {
            input.drain(&context.shared, unsafe { geometry.as_ref() })
        })
    }));
    finish_input_callback(context, result)
}

/// `rdx_video_display_turn` (`video_session.h`).
type DisplayTurn = extern "C" fn(*mut c_void, *mut c_void, *mut u32, *mut u32) -> u32;

/// The main thread's display turn, before its input tick and drain, with the capture handle
/// (null before capture exists). Writes the display shown, 0 for none, and how many there
/// are, 0 in a session that does not follow displays. Returns nonzero to end the session.
/// A still the session's loop asked for starts here first: the turn has the capture handle, and
/// the input wake that the still's hand-off signals brings it at once.
extern "C" fn display_turn(
    context: *mut c_void,
    capture: *mut c_void,
    position: *mut u32,
    count: *mut u32,
) -> u32 {
    // Native invalidates the wake source and stops the timer before this context is freed.
    let context = unsafe { &*context.cast::<Context>() };
    let result = catch_unwind(AssertUnwindSafe(|| {
        #[cfg(feature = "public-session")]
        stills::start_still(&context.shared, capture);
        if !context.shared.follows_displays() {
            return None;
        }
        // A turn reached again from within a turn waits for the next one.
        let (Ok(mut watch), Ok(mut input)) = (
            context.displays.try_borrow_mut(),
            context.input.try_borrow_mut(),
        ) else {
            return None;
        };
        let capture = displays::NativeCapture::new(capture, context.library_max_fps);
        let shared = &context.shared;
        let mut rebind = |geometry: &Geometry| input.rebind(shared, geometry);
        displays::follow_displays(shared, &mut watch, &capture, &mut rebind)
    }));
    let shown = match result {
        Ok(shown) => shown,
        Err(panic) => return finish_input_callback(context, Err(panic)),
    };
    let (shown_position, shown_count) = shown.unwrap_or((0, 0));
    // SAFETY: the native caller passes writable values that outlive this call, or none.
    if let Some(position) = unsafe { position.as_mut() } {
        *position = shown_position;
    }
    if let Some(count) = unsafe { count.as_mut() } {
        *count = shown_count;
    }
    0
}

/// Returns 1 and the box when the main thread should resize capture to the viewer; 0 x 0
/// means native size. Called from the timer tick while capture exists.
extern "C" fn viewport_tick(context: *mut c_void, width: *mut u32, height: *mut u32) -> i32 {
    let context = unsafe { &*context.cast::<Context>() };
    // The native caller passes writable values that outlive this call.
    let (Some(width), Some(height)) = (unsafe { width.as_mut() }, unsafe { height.as_mut() })
    else {
        return 0;
    };
    match catch_unwind(AssertUnwindSafe(|| context.shared.viewport_due())) {
        Ok(Some(requested)) => {
            let (requested_width, requested_height) = requested.edges();
            *width = requested_width.into();
            *height = requested_height.into();
            1
        }
        Ok(None) => 0,
        Err(_) => {
            context.shared.stop();
            0
        }
    }
}

/// Native reports the capture's sampling rate once it has chosen it, before capture
/// begins, so the first frame is paced for it.
extern "C" fn capture_rate(context: *mut c_void, capture_fps: u32) {
    let context = unsafe { &*context.cast::<Context>() };
    if let Some(sampling) = context.shared.sampling_rate.get() {
        sampling.set(capture_fps);
    }
}

extern "C" fn latency_report(
    context: *mut c_void,
    delivery: *const LatencySummary,
    early: *const LatencySummary,
    capture_fps: u32,
    audio_source: u32,
) {
    let context = unsafe { &*context.cast::<Context>() };
    // The native caller passes summaries that outlive this call.
    if let Some(delivery) = unsafe { delivery.as_ref() } {
        let mut latency = context.shared.latency();
        latency.delivery = Some(*delivery);
        latency.capture_early = unsafe { early.as_ref() }.copied();
        latency.capture_fps = (capture_fps != 0).then_some(capture_fps);
        latency.audio_source = audio_source;
    }
}

/// Ends the session when an input callback failed or panicked; returns the native status.
fn finish_input_callback(context: &Context, result: std::thread::Result<Result<()>>) -> u32 {
    let failure = match result {
        Ok(Ok(())) => return 0,
        Ok(Err(stage)) => stage,
        Err(_) => "input_callback_panicked",
    };
    context.shared.stop();
    let uncertain = context.input.borrow_mut().close();
    *context.input_failure.borrow_mut() = Some(if uncertain {
        "input_cleanup_uncertain"
    } else {
        failure
    });
    1
}

type PixelCallback = extern "C" fn(*mut c_void, *mut c_void, i64) -> i32;
/// Capture's optional system audio callback; native captures no audio without one.
#[cfg(feature = "public-session")]
type AudioCallback = extern "C" fn(*mut c_void, *const i16, usize, i64);

impl Shared {
    /// The pixel callback when this host serves Direct sessions, which capture installs
    /// before it begins (docs/direct.md §8.2). Without it no Direct media starts, and the
    /// session ends as `direct_unavailable`.
    fn pixel_callback_for_capture(&self) -> Option<PixelCallback> {
        let answers = crate::direct_media::serves_direct_sessions();
        self.pixel_callback.store(answers, Ordering::Release);
        answers.then_some(pixel_sample as PixelCallback)
    }
}

/// Capture's pixel callback: runs for every complete sample, on the capture queue, with the
/// sample's borrowed IOSurface-backed pixel buffer. Returns 0, so capture copies no bytes of
/// it.
extern "C" fn pixel_sample(context: *mut c_void, pixels: *mut c_void, timestamp_us: i64) -> i32 {
    let shared = unsafe { &*context.cast::<Shared>() };
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: capture lends the sample's pixel buffer for the duration of this callback.
        if unsafe { shared.direct.sample(pixels, timestamp_us) } {
            shared.wake_sender();
        }
        shared.latency().presented(timestamp_us);
        shared
            .newest_sample_us
            .fetch_max(timestamp_us, Ordering::SeqCst);
    }));
    if result.is_err() {
        shared.stop();
    }
    0
}

#[cfg(feature = "direct-audio")]
extern "C" fn audio(
    context: *mut c_void,
    samples: *const i16,
    sample_count: usize,
    timestamp_us: i64,
) {
    let shared = unsafe { &*context.cast::<Shared>() };
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        if shared.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        if samples.is_null() || sample_count != 960 {
            return Err("capture_audio_bounds");
        }
        // The capture adapter owns this fixed block until the callback returns.
        let borrowed = unsafe { std::slice::from_raw_parts(samples, sample_count) };
        let block = StereoPcm10ms::new(
            borrowed.try_into().map_err(|_| "capture_audio_bounds")?,
            timestamp_us,
        )
        .map_err(|_| "capture_audio_invalid")?;
        shared.publish_audio(block)
    }));
    if !matches!(result, Ok(Ok(()))) {
        shared.stop();
    }
}

/// The Direct media of a session without a WebRTC peer: a version 2 controller bound to the
/// admitted connection, with the session's input and viewport as admission settled them.
/// None when capture runs no pixel callback, the binding cannot be computed or the encoder
/// cannot be made, and then no Direct attempt starts.
#[cfg(feature = "public-session")]
fn start_direct_session(
    shared: &Arc<Shared>,
    session: &Session,
    wake: SenderWake,
) -> Option<DirectSession> {
    if !shared.pixel_callback.load(Ordering::Acquire) {
        return None;
    }
    let binding = session.direct_binding()?;
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
    let input = shared.settle_direct_features_with_policy(session.features(), policy);
    shared.latency().direct_started_us = Some(rdx_direct_media::now_us());
    let fault = development_fault();
    DirectSession::start_standalone(
        &shared.direct,
        wake,
        input,
        fault,
        *binding.as_bytes(),
        session.features().contains(rdx_session::FEATURE_HEVC_444),
    )
}

/// The host's sound setting, `sound`, kept for `session` when capture hands it the
/// computer's sound (the Direct audio design, §5.1 and §5.6): only when it settled `audio`,
/// which only a host built with `direct-audio` answers, and only while it shares sound. A
/// session that is given none of the sound keeps no setting either: it holds no word of the
/// host's.
#[cfg(feature = "public-session")]
fn captures_audio(session: &Session, sound: SoundSession) -> Option<SoundSession> {
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
    let has_sound =
        policy.should_enable_audio(session.features().contains(rdx_session::FEATURE_AUDIO));
    (cfg!(feature = "direct-audio") && has_sound).then_some(sound)
}

/// Whether `session` settled `microphone` so its host setting session stays tracked.
#[cfg(feature = "public-session")]
fn takes_mic(session: &Session, mic: MicSession) -> Option<MicSession> {
    let policy = rdx_host::tailscale_policy::SessionPolicy::for_session(session);
    if cfg!(feature = "direct-audio")
        && policy.should_enable_mic(session.features().contains(rdx_session::FEATURE_MICROPHONE))
    {
        Some(mic)
    } else {
        mic.went_by(mic.now().turn);
        None
    }
}

/// Capture's sound sources, `RDX_DESKTOP_AUDIO_*` of `desktop_capture.h`.
#[cfg(feature = "public-session")]
const AUDIO_SOURCE_SCREEN_CAPTURE: u32 = 1;
#[cfg(feature = "public-session")]
const AUDIO_SOURCE_TAP: u32 = 2;

/// Where a session asks capture for its sound (issue 171): the Core Audio tap, which capture
/// leaves to ScreenCaptureKit when it cannot make one, unless the development default
/// `RDXDirectAudioTap` (`tap_preference`: -1 absent, 1 for "1", 0 for anything else) keeps
/// it on ScreenCaptureKit.
#[cfg(feature = "public-session")]
fn audio_source(tap_preference: i32) -> u32 {
    if tap_preference != 0 {
        AUDIO_SOURCE_TAP
    } else {
        AUDIO_SOURCE_SCREEN_CAPTURE
    }
}

/// What capture's stream delivers, `RDX_DESKTOP_PIXELS_*` of `desktop_capture.h`.
#[cfg(feature = "public-session")]
const PIXELS_BGRA: u32 = 0;
#[cfg(feature = "public-session")]
const PIXELS_NV12: u32 = 1;

/// What a session asks capture to deliver (docs/direct.md §8.2): NV12 for the Direct encoder,
/// unless `RDXDirectCaptureNV12` is "0"; BGRA otherwise, and without a pixel callback.
#[cfg(feature = "public-session")]
fn capture_pixels(has_pixel_callback: bool, nv12_preference: i32) -> u32 {
    if has_pixel_callback && nv12_preference != 0 {
        PIXELS_NV12
    } else {
        PIXELS_BGRA
    }
}

/// A desktop session (the standalone Direct session design, "Host: peerless loop and
/// access"): no libwebrtc peer. Capture feeds the Direct encoder alone, and the session's
/// sound lane when it settled `audio` (the Direct audio design, §5.1), and
/// `direct_session::run` carries the session's signals. A session whose Direct media cannot
/// start ends here, and its viewer reads a closed connection.
#[cfg(feature = "public-session")]
async fn send_direct(
    mut session: Session,
    shared: &Arc<Shared>,
    routes: &Arc<Routes>,
    sound: Option<SoundSession>,
    mic: Option<MicSession>,
) -> Result<()> {
    let limits = direct_session::Limits::from_now();
    if shared.stopping.load(Ordering::Acquire) {
        session.close().await.map_err(|_| "close_session")?;
        shared.cleanup_confirmed.store(true, Ordering::Release);
        return Ok(());
    }
    let wake = SenderWake::default();
    let _ = shared.sender_wake.set(wake.clone());
    let _ = shared.sampling_rate.set(SamplingRate::default());
    // The route setting routes a session that was let in over Tailscale, and only that one.
    let offer = routes.open(session.lan_approval().is_some());
    let ended = match start_direct_session(shared, &session, wake.clone()) {
        Some(direct) => {
            // The encoder is installed, so capture may start.
            shared.authenticated.store(true, Ordering::Release);
            let settings = direct_session::Settings { offer, sound, mic };
            let running = direct_session::run(
                &mut session,
                shared,
                settings,
                direct,
                HostClipboard::new(),
                wake,
                limits,
            );
            Some(running.await)
        }
        None => None,
    };
    let result = ended
        .as_ref()
        .map_or(Err("direct_unavailable"), |ended| ended.result);
    let clipboard_cleanup = ended.as_ref().is_none_or(|ended| ended.cleanup_confirmed);
    // A session that was ended for its peer's access stops the run at its next receive or
    // send, whatever stage that is. The session says why, and the host reports the end by
    // that reason and not by the stage.
    if let (Err(_), Some(end)) = (&result, session.access_end()) {
        let _ = shared.access_end.set(end);
    }
    shared.stop();
    if let Some(ended) = ended {
        *shared
            .direct_report
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(ended.report);
    }
    // Media and input have stopped. Closing waits for the word the session itself writes
    // when it ended for access.
    let session_closed = session.close().await.map_err(|_| "close_session");
    shared.cleanup_confirmed.store(
        session_closed.is_ok() && clipboard_cleanup,
        Ordering::Release,
    );
    result.and(session_closed)
}

#[cfg(feature = "public-session")]
pub(super) struct SessionOwner {
    context: Box<Context>,
    native: *mut c_void,
}

#[cfg(feature = "public-session")]
pub(super) enum SessionProgress {
    Active { captured: bool, input_ready: bool },
    Draining,
    CleanupUncertain(Uncertainty),
    Finished { operation_failed: bool },
}

/// How a finished session ended.
#[cfg(feature = "public-session")]
pub(super) struct SessionEnd {
    /// What the session's media worker ended with.
    pub worker: Result<()>,
    /// Why the session was ended for its peer's access, when that is what stopped the worker.
    pub access: Option<AccessEnd>,
}

/// What a session's unconfirmed cleanup is about. Ending the process ends the capture
/// stream's client side, but it would not release keys or buttons the session holds.
#[cfg(feature = "public-session")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Uncertainty {
    pub capture: bool,
    pub input: bool,
}

#[cfg(feature = "public-session")]
impl Uncertainty {
    pub fn capture_only(self) -> bool {
        self.capture && !self.input
    }

    pub fn label(self) -> &'static str {
        match (self.capture, self.input) {
            (true, true) => "both",
            (true, false) => "capture",
            (false, true) => "input",
            (false, false) => "none",
        }
    }
}

/// Native tick flags: 1 finished, 2 operation failed, 4 capture cleanup uncertain. A
/// finished session whose media close was not confirmed is uncertain about neither
/// capture nor input.
#[cfg(feature = "public-session")]
fn cleanup_uncertainty(
    flags: u32,
    input_uncertain: bool,
    media_confirmed: bool,
) -> Option<Uncertainty> {
    let capture = flags & 4 != 0;
    if capture || input_uncertain {
        return Some(Uncertainty {
            capture,
            input: input_uncertain,
        });
    }
    (flags & 1 != 0 && !media_confirmed).then_some(Uncertainty {
        capture: false,
        input: false,
    })
}

/// Numbers for the session watchdog line.
#[cfg(feature = "public-session")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SessionDiagnostics {
    pub worker_finished: bool,
    pub capture_phase: u32,
    pub cleanup: u32,
    pub updating: bool,
}

#[cfg(feature = "public-session")]
impl SessionOwner {
    /// Starts the session that admission settled, whose lists of addresses go by `routes`.
    /// `sound` is the host's sound setting, opened before the session was answered. Capture
    /// hands the session sound only when it may carry it ([`captures_audio`]). Admission
    /// settles nothing but a `direct` session on a host, and any other is refused here.
    pub fn start(
        session: Session,
        routes: &Arc<Routes>,
        sound: SoundSession,
        mic: MicSession,
    ) -> Result<Self> {
        if session.transport() != rdx_session::Transport::Direct {
            mic.went_by(mic.now().turn);
            return Err("session_not_direct");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "runtime")?;
        let shared = Arc::new(Shared::default());
        let sound = captures_audio(&session, sound);
        let mic = takes_mic(&session, mic);
        #[cfg(feature = "direct-audio")]
        let audio_callback = sound.is_some().then_some(audio as AudioCallback);
        // A host built without the codec gives no session sound ([`captures_audio`]).
        #[cfg(not(feature = "direct-audio"))]
        let audio_callback: Option<AudioCallback> = None;
        let sound_source = audio_source(unsafe { rdx_desktop_audio_tap_preference() });
        let routes = Arc::clone(routes);
        // Decided before the worker starts: the session is already authenticated, so the
        // worker creates Direct media at once when capture will run the pixel callback.
        let pixel_callback = shared.pixel_callback_for_capture();
        let pixel_format = if session.features().contains(rdx_session::FEATURE_HEVC_444) {
            PIXELS_BGRA
        } else {
            capture_pixels(pixel_callback.is_some(), unsafe {
                rdx_desktop_capture_nv12_preference()
            })
        };
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("rdx-public-session".into())
            .spawn(move || {
                prefer_interactive_scheduling();
                let serving = send_direct(session, &worker_shared, &routes, sound, mic);
                let result = runtime.block_on(serving);
                worker_shared.stop();
                result
            })
            .map_err(|_| "worker_start")?;
        let mut context = Box::new(Context {
            shared: Arc::clone(&shared),
            worker,
            input: RefCell::new(MainInput::Waiting),
            input_failure: RefCell::new(None),
            displays: RefCell::default(),
            library_max_fps: crate::direct_media::MAX_EXPECTED_FPS,
        });
        let native = unsafe {
            rdx_video_session_create(
                (&mut *context as *mut Context).cast(),
                Arc::as_ptr(&shared).cast_mut().cast(),
                poll,
                stop,
                audio_callback,
                input_tick,
                input_drain,
                attach_input_wake,
                viewport_tick,
                latency_report,
                capture_rate,
                context.library_max_fps,
                pixel_callback,
                display_turn,
                sound_source,
                pixel_format,
            )
        };
        if native.is_null() {
            shared.stop();
            let _ = context.worker.join();
            return Err("native_session_create");
        }
        Ok(Self { context, native })
    }

    pub fn stop(&mut self) {
        stop((&mut *self.context as *mut Context).cast());
    }

    /// Whether a remote viewer's microphone is actively live on this session.
    pub fn is_mic_active(&self) -> bool {
        self.context.shared.mic_active.load(Ordering::Acquire)
    }

    /// Stops the session because the host itself is stopping, which the session tells its
    /// viewer; one that is stopped for another reason says only that it ends.
    pub fn stop_with_host(&mut self) {
        self.context.shared.note_host_stopping();
        self.stop();
    }

    pub fn tick(&mut self) -> SessionProgress {
        app_window::hand_app_window(&self.context.shared, self.native);
        let flags = unsafe { rdx_video_session_tick(self.native) };
        let shared = &self.context.shared;
        app_window::read_app_window(shared, self.native);
        let input_uncertain = matches!(
            *self.context.input_failure.borrow(),
            Some("input_cleanup_uncertain")
        );
        let media_confirmed = shared.cleanup_confirmed.load(Ordering::Acquire);
        if let Some(uncertainty) = cleanup_uncertainty(flags, input_uncertain, media_confirmed) {
            return SessionProgress::CleanupUncertain(uncertainty);
        }
        if flags & 1 != 0 {
            return SessionProgress::Finished {
                operation_failed: flags & 2 != 0 || self.context.input_failure.borrow().is_some(),
            };
        }
        if shared.stopping.load(Ordering::Acquire) {
            return SessionProgress::Draining;
        }
        SessionProgress::Active {
            captured: shared.has_captured(),
            input_ready: matches!(*self.context.input.borrow(), MainInput::Active { .. }),
        }
    }

    pub fn diagnostics(&self) -> SessionDiagnostics {
        let (mut phase, mut cleanup, mut updating) = (0, 0, 0);
        unsafe {
            rdx_video_session_capture_status(self.native, &mut phase, &mut cleanup, &mut updating)
        };
        SessionDiagnostics {
            worker_finished: self.context.worker.is_finished(),
            capture_phase: phase,
            cleanup,
            updating: updating == 1,
        }
    }

    pub fn finish(self) -> std::result::Result<SessionEnd, Self> {
        if !self
            .context
            .shared
            .cleanup_confirmed
            .load(Ordering::Acquire)
            || unsafe { rdx_video_session_release(self.native) } != 0
        {
            return Err(self);
        }
        let mut direct = self.context.shared.direct_report();
        let mut latency = self.context.shared.latency();
        if let Some(audio) = direct.as_mut().and_then(|report| report.audio.as_mut()) {
            audio.source = u64::from(latency.audio_source);
        }
        latency.direct = direct;
        latency.log();
        drop(latency);
        let access = self.context.shared.access_end.get().copied();
        let worker = self
            .context
            .worker
            .join()
            .map_err(|_| "worker_panicked")
            .and_then(|result| result);
        Ok(SessionEnd { worker, access })
    }
}

#[cfg(feature = "public-session")]
extern "C" {
    fn rdx_video_session_create(
        context: *mut c_void,
        frame_context: *mut c_void,
        poll: extern "C" fn(*mut c_void) -> u32,
        stop: extern "C" fn(*mut c_void),
        audio: Option<AudioCallback>,
        input_tick: extern "C" fn(*mut c_void, *const Geometry, *mut i32) -> u32,
        input_drain: extern "C" fn(*mut c_void, *const Geometry) -> u32,
        attach_input_wake: extern "C" fn(*mut c_void, *mut c_void),
        viewport: extern "C" fn(*mut c_void, *mut u32, *mut u32) -> i32,
        latency_report: extern "C" fn(
            *mut c_void,
            *const LatencySummary,
            *const LatencySummary,
            u32,
            u32,
        ),
        capture_rate: extern "C" fn(*mut c_void, u32),
        library_max_fps: u32,
        pixel: Option<PixelCallback>,
        display_turn: DisplayTurn,
        audio_source: u32,
        pixel_format: u32,
    ) -> *mut c_void;
    fn rdx_desktop_audio_tap_preference() -> i32;
    fn rdx_desktop_capture_nv12_preference() -> i32;
    fn rdx_video_session_tick(owner: *mut c_void) -> u32;
    fn rdx_video_session_release(owner: *mut c_void) -> u32;
    fn rdx_video_session_capture_status(
        owner: *mut c_void,
        phase: *mut u32,
        cleanup: *mut u32,
        updating: *mut i32,
    ) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_latency::{
        direct_audio_stages, direct_key_stages, direct_stages, is_stage_name,
        tests::{assert_line_grammar, direct_report, keyed_report, worst_case},
    };
    use rdx_host::media_primitives::sender_wait::POLL_INTERVAL;

    #[cfg(feature = "public-session")]
    mod direct_features {
        use super::*;
        use crate::audio_setting::Sharing;
        use crate::clipboard_session::{ClipboardAccess, ClipboardJob};
        use crate::direct_session::tests::{desk_test, joined_asking, Host};
        use rdx_clipboard::{Deadline, Operation, Outcome};
        use rdx_session::clipboard::{
            ClipboardEngine, ClipboardMessage, Direction, Effect, Status,
        };
        use rdx_session::{DesktopRequest, Features, Signal, Transport};
        use std::io;

        const CLIPBOARD_BYTES: usize = rdx_session::clipboard::MAX_TEXT_BYTES;
        const CLIPBOARD_NOW_NS: u64 = 0;

        struct LocalClipboard {
            writes: Arc<Mutex<Vec<String>>>,
            write_polled: Arc<AtomicBool>,
            allow_write: Arc<AtomicBool>,
            job_dropped: Arc<AtomicBool>,
            progress: Arc<tokio::sync::Notify>,
        }

        struct LocalJob {
            outcome: Option<Outcome>,
            gate: Arc<AtomicBool>,
            polled: Arc<AtomicBool>,
            dropped: Arc<AtomicBool>,
            cancelled: AtomicBool,
            progress: Arc<tokio::sync::Notify>,
        }

        impl ClipboardJob for LocalJob {
            fn poll(&mut self) -> Option<Outcome> {
                if !self.polled.swap(true, Ordering::AcqRel) {
                    self.progress.notify_one();
                }
                if self.cancelled.load(Ordering::Acquire) {
                    self.outcome.take().map(|_| Outcome::Cancelled {})
                } else if self.gate.load(Ordering::Acquire) {
                    self.outcome.take()
                } else {
                    None
                }
            }

            fn cancel(&self) {
                self.cancelled.store(true, Ordering::Release);
            }

            fn finish(&mut self) -> bool {
                self.cancel();
                true
            }
        }

        impl Drop for LocalJob {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        impl ClipboardAccess for LocalClipboard {
            fn now_ns(&self) -> u64 {
                // Both engines share a fixed OS clock so worker scheduling cannot expire a transfer.
                CLIPBOARD_NOW_NS
            }

            fn start(
                &mut self,
                operation: Operation,
                _deadline: Deadline,
            ) -> io::Result<Box<dyn ClipboardJob>> {
                let (outcome, gate, polled) = match operation {
                    Operation::Read => (
                        Outcome::Text {
                            text: "f".repeat(CLIPBOARD_BYTES),
                        },
                        Arc::new(AtomicBool::new(true)),
                        Arc::new(AtomicBool::new(false)),
                    ),
                    Operation::Write(text) => {
                        self.writes.lock().unwrap().push(text);
                        (
                            Outcome::Written {},
                            Arc::clone(&self.allow_write),
                            Arc::clone(&self.write_polled),
                        )
                    }
                    Operation::RequestSetup | Operation::ReadAny | Operation::WritePng(_) => {
                        return Err(io::ErrorKind::Unsupported.into())
                    }
                };
                Ok(Box::new(LocalJob {
                    outcome: Some(outcome),
                    gate,
                    polled,
                    dropped: Arc::clone(&self.job_dropped),
                    cancelled: AtomicBool::new(false),
                    progress: Arc::clone(&self.progress),
                }))
            }
        }

        struct Viewer {
            session: Session,
            clipboard: ClipboardEngine,
            cursor: Vec<Vec<u8>>,
            results: Vec<Status>,
            written: Vec<String>,
            progress: Arc<tokio::sync::Notify>,
        }

        impl Viewer {
            async fn written(mut receipt: rdx_session::SendReceipt) {
                while receipt.try_complete().unwrap().is_none() {
                    tokio::task::yield_now().await;
                }
            }

            async fn send_clipboard(&mut self, message: ClipboardMessage) {
                loop {
                    if let Some(receipt) = self.session.enqueue_clipboard(message.clone()).unwrap()
                    {
                        Self::written(receipt).await;
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            }

            async fn effects(&mut self, effects: Vec<Effect>) {
                let mut effects = VecDeque::from(effects);
                while let Some(effect) = effects.pop_front() {
                    match effect {
                        Effect::Send(message) => self.send_clipboard(message).await,
                        Effect::Read { id, .. } => effects.extend(self.clipboard.read_completed(
                            &id,
                            Ok(Some("f".repeat(CLIPBOARD_BYTES))),
                            CLIPBOARD_NOW_NS,
                        )),
                        Effect::Write { id, content, .. } => {
                            let rdx_session::clipboard::Content::Text(text) = content else {
                                panic!("the stand-in moves text");
                            };
                            self.written.push(text);
                            effects.extend(self.clipboard.write_completed(
                                &id,
                                Status::Success,
                                CLIPBOARD_NOW_NS,
                            ));
                        }
                        Effect::CancelLocal { .. } => panic!("no viewer OS job is pending"),
                        Effect::Result { status, .. } => self.results.push(status),
                    }
                }
            }

            async fn turn(&mut self) {
                let signal = if let Some(message) = self.clipboard.next_transfer_message() {
                    self.send_clipboard(message).await;
                    self.session.receive(Duration::ZERO).await.unwrap()
                } else {
                    tokio::select! {
                        received = self.session.receive(Duration::from_secs(60)) => received.unwrap(),
                        () = self.progress.notified() => None,
                    }
                };
                match signal {
                    Some(Signal::Control { message }) => self.cursor.push(message),
                    Some(Signal::Clipboard { message }) => {
                        let effects = self
                            .clipboard
                            .on_message(message, CLIPBOARD_NOW_NS)
                            .unwrap();
                        self.effects(effects).await;
                    }
                    Some(Signal::Direct { .. }) | None => {}
                    Some(Signal::Disconnect) => {}
                    Some(
                        Signal::Offer { .. }
                        | Signal::Answer { .. }
                        | Signal::Ice { .. }
                        | Signal::Ended { .. }
                        | Signal::Still { .. },
                    ) => panic!("unexpected host signal"),
                }
            }

            async fn until(&mut self, there: impl Fn(&Self) -> bool) {
                while !there(self) {
                    self.turn().await;
                }
            }
        }

        /// Exercises negotiation, relay ordering and receipts with the real broker.
        /// Only OS clipboard operations and their clock are replaced; both engines are real.
        #[test]
        fn a_settled_direct_session_relays_cursor_and_clipboard_both_ways() {
            desk_test(|store| async move {
                let request = DesktopRequest {
                    transport: Transport::Direct,
                    features: Features::new(vec![
                        rdx_session::FEATURE_CURSOR.into(),
                        rdx_session::FEATURE_CLIPBOARD.into(),
                    ])
                    .unwrap(),
                };
                let (session, peer, _host_store, _viewer_store) =
                    joined_asking(store, request).await;
                let writes = Arc::new(Mutex::new(Vec::new()));
                let write_polled = Arc::new(AtomicBool::new(false));
                let allow_write = Arc::new(AtomicBool::new(false));
                let job_dropped = Arc::new(AtomicBool::new(false));
                let progress = Arc::new(tokio::sync::Notify::new());
                let access = LocalClipboard {
                    writes: Arc::clone(&writes),
                    write_polled: Arc::clone(&write_polled),
                    allow_write: Arc::clone(&allow_write),
                    job_dropped: Arc::clone(&job_dropped),
                    progress: Arc::clone(&progress),
                };
                let routes = Routes::new();
                routes.set_entries(vec![rdx_direct_media::PathEntry {
                    class: rdx_direct_media::PathClass::Wired,
                    address: std::net::Ipv4Addr::LOCALHOST.into(),
                }]);
                let mut host = Host::start(
                    session,
                    routes.open(true),
                    direct_session::Limits::from_now(),
                    HostClipboard::with_access(Box::new(access)),
                );
                let mut viewer = Viewer {
                    session: peer,
                    clipboard: ClipboardEngine::new(
                        rdx_session::clipboard::Role::Viewer,
                        rdx_session::clipboard::Settled::TEXT,
                    ),
                    cursor: Vec::new(),
                    results: Vec::new(),
                    written: Vec::new(),
                    progress,
                };
                viewer
                    .until(|viewer| {
                        viewer
                            .cursor
                            .iter()
                            .any(|packet| packet[5] == rdx_input::cursor::KIND_HELLO)
                    })
                    .await;
                let mode = rdx_input::cursor::encode_mode(rdx_input::cursor::CursorMode::Local);
                let receipt = viewer.session.enqueue_control(&mode).unwrap().unwrap();
                Viewer::written(receipt).await;
                let effects = viewer.clipboard.set_connected(true);
                viewer.effects(effects).await;
                viewer.until(|viewer| viewer.clipboard.available()).await;

                let (_, effects) = viewer
                    .clipboard
                    .start(Direction::Send, CLIPBOARD_NOW_NS)
                    .unwrap();
                viewer.effects(effects).await;
                viewer.until(|_| write_polled.load(Ordering::Acquire)).await;
                let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
                png.resize(rdx_input::cursor::MAX_PNG_BYTES, 0);
                let image = rdx_input::cursor::CursorImage {
                    png: png.clone(),
                    width: 32,
                    height: 32,
                    hotspot_x: 1,
                    hotspot_y: 2,
                    scale: 2,
                };
                assert!(!host.shared.tick_cursor(|_| Some((7, Some(image)))));
                viewer
                    .until(|viewer| {
                        viewer
                            .cursor
                            .iter()
                            .filter(|packet| packet[5] == rdx_input::cursor::KIND_SHAPE)
                            .count()
                            == 3
                    })
                    .await;
                let chunks: Vec<_> = viewer
                    .cursor
                    .iter()
                    .filter(|packet| packet[5] == rdx_input::cursor::KIND_SHAPE)
                    .collect();
                for (index, packet) in chunks.iter().enumerate() {
                    assert!(packet.len() <= rdx_session::MAX_CONTROL_MESSAGE);
                    assert_eq!(&packet[10..12], &[index as u8, 3]);
                    assert_eq!(&packet[12..16], &(png.len() as u32).to_be_bytes());
                    assert_eq!(&packet[16..25], &[0, 32, 0, 32, 0, 1, 0, 2, 2]);
                }
                let bytes: Vec<_> = chunks
                    .iter()
                    .flat_map(|packet| {
                        packet[rdx_input::cursor::SHAPE_HEADER_LEN..]
                            .iter()
                            .copied()
                    })
                    .collect();
                assert_eq!(bytes, png);

                assert_eq!(*writes.lock().unwrap(), ["f".repeat(CLIPBOARD_BYTES)]);
                assert!(viewer.results.is_empty(), "OS completion has not arrived");
                allow_write.store(true, Ordering::Release);
                viewer.until(|viewer| viewer.results.len() == 1).await;
                assert_eq!(viewer.results, [Status::Success]);
                assert!(job_dropped.load(Ordering::Acquire));
                let (_, effects) = viewer
                    .clipboard
                    .start(Direction::Receive, CLIPBOARD_NOW_NS)
                    .unwrap();
                viewer.effects(effects).await;
                viewer.until(|viewer| viewer.results.len() == 2).await;
                assert_eq!(viewer.written, ["f".repeat(CLIPBOARD_BYTES)]);
                assert_eq!(viewer.results, [Status::Success, Status::Success]);

                viewer.session.send(Signal::Disconnect).await.unwrap();
                let (ended, access) = (&mut host.running).await.unwrap();
                assert_eq!((ended.result, access), (Ok(()), None));
                viewer.session.close().await.unwrap();
            });
        }

        /// The Direct audio design, §5.1, §5.6 and §8 "Only when asked": capture hands the
        /// computer's sound to a session only when it settled `audio`, which only a host
        /// built with `direct-audio` lets it, whether or not the host shares sound as it
        /// starts; such a session follows the setting itself.
        #[test]
        fn a_session_gets_the_sound_only_when_it_settled_audio() {
            let audio = [rdx_session::FEATURE_INPUT, rdx_session::FEATURE_AUDIO];
            let cases: [(Transport, &[&str], bool, bool); 4] = [
                (
                    Transport::Direct,
                    &[rdx_session::FEATURE_INPUT],
                    true,
                    false,
                ),
                (
                    Transport::Direct,
                    &[rdx_session::FEATURE_INPUT],
                    false,
                    false,
                ),
                (
                    Transport::Direct,
                    &audio,
                    true,
                    cfg!(feature = "direct-audio"),
                ),
                (
                    Transport::Direct,
                    &audio,
                    false,
                    cfg!(feature = "direct-audio"),
                ),
            ];
            for (transport, names, shares, captures) in cases {
                desk_test(|store| async move {
                    let owned = names.iter().map(|name| (*name).to_owned()).collect();
                    let asked = DesktopRequest {
                        transport,
                        features: Features::new(owned).unwrap(),
                    };
                    let honoured = [rdx_session::FEATURE_INPUT, rdx_session::FEATURE_AUDIO];
                    let honoured = honoured.map(str::to_owned).to_vec();
                    let service =
                        rdx_session::DesktopService::with_direct(Features::new(honoured).unwrap());
                    let (mut host, mut viewer, _host_store, _viewer_store) =
                        crate::direct_session::tests::joined_with(store, asked, &service).await;
                    assert_eq!(host.transport(), transport);
                    let has_sound = host.features().contains(rdx_session::FEATURE_AUDIO);
                    assert_eq!(has_sound, names.contains(&rdx_session::FEATURE_AUDIO));
                    let sharing = Sharing::new();
                    sharing.set_shares(shares);
                    let sound = sharing.open();
                    assert_eq!(
                        captures_audio(&host, sound).is_some(),
                        captures,
                        "{transport:?} {names:?} shares {shares}"
                    );
                    host.close().await.unwrap();
                    viewer.close().await.unwrap();
                });
            }
        }

        /// Issue 171: a session asks capture for the Core Audio tap, and the development
        /// default `RDXDirectAudioTap` set to anything but "1" keeps it on ScreenCaptureKit's
        /// sound, to compare the two.
        #[test]
        fn a_session_asks_for_the_tap_unless_the_default_keeps_screen_capture() {
            let (tap, screen) = (AUDIO_SOURCE_TAP, AUDIO_SOURCE_SCREEN_CAPTURE);
            for (preference, source) in [(-1, tap), (1, tap), (0, screen)] {
                assert_eq!(audio_source(preference), source, "preference {preference}");
            }
        }

        /// docs/direct.md §8.2: a session captures NV12 for the Direct encoder unless the
        /// development default `RDXDirectCaptureNV12` is "0", and keeps BGRA when its capture
        /// runs no pixel callback.
        #[test]
        fn a_session_captures_nv12_unless_the_default_keeps_bgra() {
            let (nv12, bgra) = (PIXELS_NV12, PIXELS_BGRA);
            let cases = [
                (true, -1, nv12),
                (true, 1, nv12),
                (true, 0, bgra),
                (false, -1, bgra),
            ];
            for (pixel_callback, preference, format) in cases {
                assert_eq!(
                    capture_pixels(pixel_callback, preference),
                    format,
                    "pixel callback {pixel_callback} preference {preference}"
                );
            }
        }
    }

    /// The Direct audio design, §5.1: the first queued block wakes the sound lane, which takes it, and not the loop, which would otherwise
    /// be woken 100 times a second. A closed feed ends the lane's wait.
    #[cfg(all(feature = "public-session", feature = "direct-audio"))]
    #[test]
    fn without_a_peer_captured_sound_wakes_the_sound_lane_and_not_the_loop() {
        let runtime = current_thread();
        let (shared, wait) = wakeable();
        let feed = shared.audio_feed();
        let (taken, took) = std::sync::mpsc::channel();
        let lane = thread::spawn(move || {
            while let Some((block, _published)) = feed.next_for_lane() {
                taken.send(block.timestamp_us()).unwrap();
            }
        });
        let block = |timestamp| StereoPcm10ms::new([0; 960], timestamp).unwrap();
        for timestamp in [1, 2] {
            shared.publish_audio(block(timestamp)).unwrap();
            let limit = Duration::from_secs(10);
            assert_eq!(took.recv_timeout(limit), Ok(timestamp), "the lane takes it");
            assert!(!woke(&wait, &runtime), "the loop sleeps on");
        }
        shared.stop();
        lane.join().unwrap();
    }

    /// `send_direct` itself, for a session that joined over LAN while media is set to stay
    /// inside Tailscale: it is served as one that joined over LAN, so the setting takes
    /// nothing from its list. When its access is taken away, the worker ends with a failure,
    /// records why the session says it ended, has stopped the session's media, and the
    /// viewer is told that reason before its connection closes.
    #[cfg(feature = "public-session")]
    #[test]
    fn a_direct_session_that_joined_over_lan_keeps_its_lan_address_and_ends_for_access() {
        use crate::direct_session::tests::{desk_test, joined, Said, Viewer, LIMIT};
        use rdx_direct_media::{PathClass, PathEntry};
        use rdx_session::EndReason;
        use std::net::IpAddr;

        desk_test(|store| async move {
            let (host_end, viewer_end, _host_store, _viewer_store) = joined(store).await;
            let approval = host_end.lan_approval().expect("a LAN approval");
            let routes = Routes::new();
            let entry = |class, address: [u8; 4]| PathEntry {
                class,
                address: IpAddr::from(address),
            };
            routes.set_entries(vec![
                entry(PathClass::Wired, [10, 0, 2, 10]),
                entry(PathClass::Tailscale, [100, 64, 0, 10]),
            ]);
            assert!(routes.keeps_inside());
            let shared = Arc::new(Shared::default());
            shared.pixel_callback.store(true, Ordering::Release);
            let (worker, lists) = (Arc::clone(&shared), Arc::clone(&routes));
            let running = tokio::task::spawn_local(async move {
                send_direct(host_end, &worker, &lists, None, None)
                    .await
                    .map(|_| ())
            });
            let mut viewer = Viewer::new(viewer_end);
            let deadline = std::time::Instant::now() + LIMIT;
            while viewer.list.is_none() {
                assert!(std::time::Instant::now() < deadline, "no address list");
                viewer.turn().await;
            }
            assert_eq!(viewer.listed(), [PathClass::Wired, PathClass::Tailscale]);

            approval.withdraw();
            while !(running.is_finished() && viewer.is_closed) {
                assert!(std::time::Instant::now() < deadline, "no end");
                viewer.turn().await;
            }
            assert!(running.await.unwrap().is_err());
            assert_eq!(shared.access_end.get(), Some(&AccessEnd::LanHostingOff));
            assert!(shared.is_stopping() && !shared.direct.is_running());
            assert_eq!(viewer.said, [Said::Ended(EndReason::LanHostingOff)]);
        });
    }

    #[cfg(feature = "public-session")]
    #[test]
    fn unconfirmed_cleanup_names_capture_and_input_separately() {
        let none = Uncertainty {
            capture: false,
            input: false,
        };
        // Native flags: 1 finished, 2 operation failed, 4 capture cleanup uncertain.
        let capture = cleanup_uncertainty(4, false, true).unwrap();
        assert_eq!((capture.label(), capture.capture_only()), ("capture", true));
        let input = cleanup_uncertainty(0, true, true).unwrap();
        assert_eq!((input.label(), input.capture_only()), ("input", false));
        let both = cleanup_uncertainty(4 | 2, true, false).unwrap();
        assert_eq!((both.label(), both.capture_only()), ("both", false));
        // Capture finished but the media session did not confirm its own close.
        assert_eq!(cleanup_uncertainty(1, false, false), Some(none));
        assert_eq!(none.label(), "none");
        assert!(!none.capture_only());
        assert_eq!(cleanup_uncertainty(1 | 2, false, true), None);
        assert_eq!(cleanup_uncertainty(0, false, false), None);
    }

    /// An RDXI packet of `kind` with a zero header and a tag byte; the mailbox reads only the kind.
    fn rdxi(kind: u8, tag: u8) -> Vec<u8> {
        let mut bytes = b"RDXI\x01".to_vec();
        bytes.push(kind);
        bytes.extend_from_slice(&[0; 24]);
        bytes.push(tag);
        bytes
    }
    const KEY: u8 = 6;
    const MOVE: u8 = 4;
    const HEARTBEAT: u8 = 2;

    fn queued(shared: &Shared) -> Vec<Vec<u8>> {
        shared
            .input
            .lock()
            .unwrap()
            .incoming
            .iter()
            .map(|entry| entry.bytes.clone())
            .collect()
    }

    #[test]
    fn dm_entries_beyond_their_limit_are_refused_and_never_end_the_session() {
        let shared = Shared::default();
        for tag in 0..DM_INPUT_QUEUE_CAPACITY as u8 {
            assert!(shared.forward_dm(&rdxi(KEY, tag), false));
        }
        assert!(
            !shared.forward_dm(&rdxi(KEY, 99), false),
            "backpressure, not a session end"
        );
        assert!(!shared.stopping.load(Ordering::Acquire));
        assert_eq!(queued(&shared).len(), DM_INPUT_QUEUE_CAPACITY);
    }

    #[test]
    fn the_main_thread_drains_in_arrival_order_and_a_drained_entry_frees_a_slot() {
        let mut mailbox = InputMailbox::default();
        for tag in 0..DM_INPUT_QUEUE_CAPACITY as u8 {
            assert!(mailbox.push_dm(&rdxi(KEY, tag), false));
        }
        assert!(!mailbox.push_dm(&rdxi(KEY, 50), false));
        assert_eq!(mailbox.pop().map(|entry| entry.bytes[30]), Some(0));
        assert!(
            mailbox.push_dm(&rdxi(KEY, 51), false),
            "a drained entry frees a slot"
        );
        let drained: Vec<u8> = std::iter::from_fn(|| mailbox.pop())
            .map(|entry| entry.bytes[30])
            .collect();
        let order: Vec<u8> = (1..DM_INPUT_QUEUE_CAPACITY as u8).chain([51]).collect();
        assert_eq!(drained, order);
    }

    #[test]
    fn dm_coalescing_touches_only_latest_dm_entries_at_the_tail() {
        let mut mailbox = InputMailbox::default();
        assert!(mailbox.push_dm(&rdxi(MOVE, 1), true));
        assert!(mailbox.push_dm(&rdxi(MOVE, 2), true), "replaces the tail");
        assert!(
            mailbox.push_dm(&rdxi(HEARTBEAT, 3), true),
            "accepted and dropped"
        );
        assert_eq!(mailbox.incoming.len(), 1);
        assert!(mailbox.push_dm(&rdxi(KEY, 4), false));
        assert!(mailbox.push_dm(&rdxi(MOVE, 5), true));
        assert!(mailbox.push_dm(&rdxi(MOVE, 6), true), "replaces the tail");
        assert!(mailbox.push_dm(&rdxi(KEY, 7), false));
        assert!(
            mailbox.push_dm(&rdxi(MOVE, 8), true),
            "never merges into a reliable dm entry"
        );
        assert!(mailbox.push_dm(&rdxi(HEARTBEAT, 9), true));
        assert!(mailbox.push_dm(&rdxi(MOVE, 10), true));
        let tags: Vec<u8> = mailbox
            .incoming
            .iter()
            .map(|entry| entry.bytes[30])
            .collect();
        assert_eq!(tags, [2, 4, 6, 7, 10]);
        let mut full = InputMailbox::default();
        for tag in 0..DM_INPUT_QUEUE_CAPACITY as u8 - 1 {
            assert!(full.push_dm(&rdxi(KEY, tag), false));
        }
        assert!(full.push_dm(&rdxi(MOVE, 1), true));
        assert!(
            full.push_dm(&rdxi(MOVE, 2), true),
            "coalescing adds no entry, so the limit does not refuse it"
        );
        assert!(!full.push_dm(&rdxi(KEY, 3), false));
    }

    #[test]
    fn each_entry_is_stamped_on_arrival_and_a_coalesced_tail_keeps_its_stamp() {
        let mut mailbox = InputMailbox::default();
        assert!(mailbox.push_dm(&rdxi(KEY, 1), false));
        assert!(mailbox.push_dm(&rdxi(MOVE, 2), true));
        let [key, moved] = [0, 1].map(|index| mailbox.incoming[index].arrived_us);
        assert!(key > 0 && moved >= key, "host-clock stamps: {key} {moved}");
        std::thread::sleep(Duration::from_millis(2));
        assert!(mailbox.push_dm(&rdxi(MOVE, 3), true), "replaces the tail");
        assert!(mailbox.push_dm(&rdxi(HEARTBEAT, 4), true), "dropped");
        let stamps: Vec<(u8, i64)> = std::iter::from_fn(|| mailbox.pop())
            .map(|entry| (entry.bytes[30], entry.arrived_us))
            .collect();
        assert_eq!(stamps, [(1, key), (3, moved)]);
    }

    /// A sink that accepts every action, as a permitted desktop does.
    struct AcceptingSink;

    impl rdx_input::InputSink for AcceptingSink {
        type Error = ();
        fn emit(&mut self, _action: Action) -> std::result::Result<(), ()> {
            Ok(())
        }
    }

    const TEST_EPOCH: u64 = 7;

    /// A controller holding a fresh grant (token 1) and the matching client packets.
    fn granted_controller() -> Controller<AcceptingSink> {
        let mut controller = Controller::new(SessionEpoch::new(TEST_EPOCH).unwrap(), AcceptingSink);
        assert!(controller.tick(Duration::ZERO).unwrap().is_some());
        controller
    }

    fn client_packet(kind: u8, sequence: u64, body: &[u8]) -> Vec<u8> {
        let mut bytes = b"RDXI\x01".to_vec();
        bytes.push(kind);
        for value in [TEST_EPOCH, 1, sequence] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn receive_to_post_is_recorded_for_applied_presses_only() {
        const RESET: u8 = 1;
        const BUTTON: u8 = 5;
        // The first press waits a head start longer than the others, so the slowest
        // recorded wait shows that each entry keeps its own arrival stamp.
        const HEAD_START: Duration = Duration::from_millis(20);
        let shared = Shared::default();
        assert!(shared.forward_dm(&client_packet(RESET, 1, &[]), false));
        assert!(shared.forward_dm(&client_packet(BUTTON, 2, &[0, 1, 0, 1, 0, 1]), false));
        std::thread::sleep(HEAD_START);
        assert!(shared.forward_dm(&client_packet(KEY, 3, &[0, 4, 1]), false));
        assert!(shared.forward_dm(&client_packet(KEY, 4, &[0, 4, 0]), false));
        assert!(shared.forward_dm(&client_packet(KEY, 5, &[0, 5, 1]), false));
        assert!(shared.forward_dm(&client_packet(KEY, 5, &[0, 6, 1]), false));
        assert!(shared.forward_dm(&client_packet(MOVE, 6, &[0, 2, 0, 2]), true));
        let mut controller = granted_controller();
        deliver_queued(&mut controller, std::time::Instant::now(), &shared).unwrap();
        assert!(queued(&shared).is_empty());
        let latency = shared.latency();
        let summary = latency.recv_to_post_dm.summary();
        assert_eq!(
            summary.count, 3,
            "the reset, the release, the replayed sequence and the move are not presses"
        );
        assert!(
            u128::try_from(summary.max_us).is_ok_and(|us| us >= HEAD_START.as_micros()),
            "the first press keeps its own arrival stamp: {summary:?}"
        );
        assert_eq!(latency.pending_posts.len(), 3);
    }

    #[test]
    fn a_dm_heartbeat_on_an_empty_mailbox_or_after_a_reliable_entry_is_queued() {
        let mut mailbox = InputMailbox::default();
        assert!(mailbox.push_dm(&rdxi(HEARTBEAT, 1), true));
        assert!(mailbox.push_dm(&rdxi(KEY, 2), false));
        assert!(mailbox.push_dm(&rdxi(HEARTBEAT, 3), true));
        assert_eq!(mailbox.incoming.len(), 3);
    }

    #[test]
    fn dm_input_wakes_the_main_thread_and_is_dropped_once_input_closed() {
        let shared = Shared::default();
        let wakes = counting_waker(&shared);
        assert!(shared.forward_dm(&rdxi(KEY, 1), false));
        assert!(shared.forward_dm(&rdxi(MOVE, 2), true));
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        shared.close_input();
        assert!(queued(&shared).is_empty());
        assert!(
            shared.forward_dm(&rdxi(KEY, 3), false),
            "accepted and dropped"
        );
        assert!(queued(&shared).is_empty());
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    fn counting_waker(shared: &Shared) -> Arc<std::sync::atomic::AtomicUsize> {
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        assert!(shared
            .input_waker
            .set(Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }))
            .is_ok());
        wakes
    }

    #[test]
    fn oversized_dm_input_is_dropped_without_waking_the_main_thread() {
        let shared = Shared::default();
        let wakes = counting_waker(&shared);
        assert!(
            shared.forward_dm(&[0; MAX_PACKET_BYTES + 1], false),
            "accepted and dropped"
        );
        assert!(queued(&shared).is_empty());
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn input_drain_waits_while_the_timer_tick_holds_the_input() {
        let input = RefCell::new(MainInput::Waiting);
        let held = input.borrow_mut();
        let mut ran = false;
        assert_eq!(
            when_input_idle(&input, |_| {
                ran = true;
                Err("unexpected")
            }),
            Ok(())
        );
        assert!(!ran);
        drop(held);
        assert_eq!(when_input_idle(&input, |_| Err("ran")), Err("ran"));
    }

    #[test]
    fn input_drain_leaves_packets_for_the_tick_until_input_is_active() {
        let shared = Shared::default();
        assert!(shared.forward_dm(&rdxi(KEY, 1), false));
        let mut input = MainInput::Waiting;
        assert_eq!(input.drain(&shared, None), Ok(()));
        assert_eq!(shared.input.lock().unwrap().incoming.len(), 1);
        shared.stop();
        assert_eq!(input.drain(&shared, None), Ok(()));
        assert!(
            matches!(input, MainInput::Waiting),
            "only the tick closes input"
        );
    }

    #[test]
    fn each_press_after_a_quiet_stream_is_matched_to_the_first_later_capture() {
        let mut latency = SessionLatency::default();
        latency.presented(0);
        latency.posted(100_000);
        latency.posted(120_000);
        latency.presented(40_000);
        assert_eq!(
            latency.pending_posts,
            [100_000, 120_000],
            "an earlier frame"
        );
        latency.presented(130_000);
        assert!(latency.pending_posts.is_empty());
        latency.posted(300_000);
        latency.presented(1_400_000);
        let summary = latency.post_to_presentation.summary();
        assert_eq!((summary.count, summary.max_us), (2, 30_000));
        assert_eq!(
            latency.unmatched_posts, 1,
            "a much later frame is not its result"
        );
        for at in 0..=MAX_PENDING_POSTS as i64 {
            latency.posted(3_000_000 + at * 1_000);
        }
        assert_eq!(latency.unmatched_posts, 2);
        assert_eq!(latency.ambiguous_posts, 0);
    }

    #[test]
    fn a_quiet_stream_then_the_flip_matches_the_flip() {
        let mut latency = SessionLatency::default();
        latency.presented(1_000_000);
        latency.posted(1_000_000 + QUIET_BEFORE_POST_US);
        latency.presented(1_067_500);
        let summary = latency.post_to_presentation.summary();
        assert_eq!((summary.count, summary.max_us), (1, 17_500));
        let mut never_presented = SessionLatency::default();
        never_presented.posted(5_000);
        never_presented.presented(22_000);
        assert_eq!(never_presented.post_to_presentation.summary().count, 1);
        assert_eq!(latency.ambiguous_posts + never_presented.ambiguous_posts, 0);
    }

    #[test]
    fn posts_while_capture_streams_at_120_fps_are_ambiguous_and_never_matched() {
        const FRAME_US: i64 = 8_333;
        let mut latency = SessionLatency::default();
        let mut posts = 0;
        for index in 0..1_200 {
            latency.presented(index * FRAME_US);
            if index % 30 == 29 {
                latency.posted(index * FRAME_US + 2_000);
                posts += 1;
            }
        }
        assert_eq!(latency.post_to_presentation.summary().count, 0);
        assert_eq!(latency.ambiguous_posts, posts);
        assert_eq!(latency.unmatched_posts, 0);
        assert!(latency.pending_posts.is_empty());
    }

    #[test]
    fn a_frame_presented_just_before_a_post_but_delivered_after_it_makes_the_post_ambiguous() {
        let mut latency = SessionLatency::default();
        latency.presented(0);
        latency.posted(200_000);
        latency.presented(195_000);
        latency.presented(217_000);
        assert_eq!(latency.post_to_presentation.summary().count, 0);
        assert_eq!(latency.ambiguous_posts, 1);
        assert!(latency.pending_posts.is_empty());
    }

    #[test]
    fn only_key_and_button_presses_start_a_measurement() {
        let packet = |kind: u8, body: &[u8]| {
            let mut bytes = b"RDXI\x01".to_vec();
            bytes.push(kind);
            for value in [1u64, 1, 1] {
                bytes.extend_from_slice(&value.to_be_bytes());
            }
            bytes.extend_from_slice(body);
            bytes
        };
        assert!(is_press(&packet(6, &[0, 4, 1])));
        assert!(is_press(&packet(6, &[0, 4, 2])));
        assert!(!is_press(&packet(6, &[0, 4, 0])));
        assert!(is_press(&packet(5, &[0, 1, 0, 1, 0, 1])));
        assert!(!is_press(&packet(5, &[0, 0, 0, 1, 0, 1])));
        assert!(!is_press(&packet(4, &[0, 1, 0, 1])));
        assert!(!is_press(&packet(2, &[])));
        assert!(!is_press(b"RDXI\x01\x06"));
    }

    #[test]
    fn the_native_sampling_rate_callback_reaches_the_sender_pacing() {
        let context = test_context(Arc::new(Shared::default()));
        capture_rate(context_ptr(&context), 90);
        let sampling = SamplingRate::default();
        assert!(context.shared.sampling_rate.set(sampling.clone()).is_ok());
        capture_rate(context_ptr(&context), 120);
        assert_eq!(sampling.get(), 120);
    }

    #[test]
    fn native_latency_report_is_kept_for_the_session_summary() {
        let context = test_context(Arc::new(Shared::default()));
        let delivery = LatencySummary {
            count: 4,
            p50_us: 8000,
            p90_us: 12_000,
            max_us: 11_500,
        };
        let early = LatencySummary {
            count: 3,
            p50_us: 6000,
            p90_us: 7000,
            max_us: 6800,
        };
        latency_report(context_ptr(&context), &delivery, &early, 120, 2);
        latency_report(context_ptr(&context), std::ptr::null(), &early, 60, 1);
        assert_eq!(context.shared.latency().delivery, Some(delivery));
        assert_eq!(context.shared.latency().capture_early, Some(early));
        assert!(stage_line(&context.shared.latency().stages())
            .ends_with(" capture_fps=120 capture_early_us count=3 p50=6000 p90=7000 max=6800"));
        assert_eq!(context.shared.latency().capture_fps, Some(120));
        assert_eq!(context.shared.latency().audio_source, 2);
    }

    /// Waits briefly for a sender wake; true when one was pending.
    fn woke(
        wait: &rdx_host::media_primitives::sender_wait::EventWait,
        runtime: &tokio::runtime::Runtime,
    ) -> bool {
        runtime.block_on(async {
            matches!(
                wait.wait(tokio::time::sleep(Duration::from_millis(20)))
                    .await,
                rdx_host::media_primitives::sender_wait::Woken::Producer
            )
        })
    }

    fn current_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn wakeable() -> (
        Arc<Shared>,
        rdx_host::media_primitives::sender_wait::EventWait,
    ) {
        let shared = Arc::new(Shared::default());
        let wake = SenderWake::default();
        assert!(shared.sender_wake.set(wake.clone()).is_ok());
        (
            shared,
            rdx_host::media_primitives::sender_wait::EventWait::new(None, Some(wake)),
        )
    }

    #[test]
    fn every_producer_the_sender_polls_wakes_it() {
        let runtime = current_thread();
        let (shared, wait) = wakeable();
        assert!(!woke(&wait, &runtime), "nothing published yet");
        shared.offer_grant([1; 24]);
        assert!(woke(&wait, &runtime), "an input grant");
        {
            let mut cursor = shared.cursor();
            cursor.viewer_support(true);
            cursor.connection_changed(true);
        }
        shared.tick_cursor(|_| Some((9, None)));
        assert!(woke(&wait, &runtime), "a new cursor shape");
        shared.tick_cursor(|_| None);
        assert!(!woke(&wait, &runtime), "an unchanged cursor");
        shared.stop();
        assert!(woke(&wait, &runtime), "stop");
        shared.offer_grant([2; 24]);
        assert!(!woke(&wait, &runtime), "no grants once input closed");
    }

    /// What a producer sleeps at least, so that the sender is waiting when it produces.
    /// Should it not be, the kept wake ends the wait on entry and the gap is the sender's
    /// own lateness.
    const HEAD_START: Duration = Duration::from_millis(2);

    /// How long the producer of `round` sleeps before it produces: the head start, and
    /// then to a different phase of the poll interval in every round.
    ///
    /// With one fixed sleep the phase would hardly vary: timer coalescing stretched about
    /// half of 6000 sleeps of 5 ms to between 6.2 and 6.3 ms. A timer started with the wait
    /// would then tick at the same distance from every wake, and one whose tick came just
    /// after that instant would look as prompt as a wake.
    fn staggered(round: u32, rounds: u32) -> Duration {
        HEAD_START + POLL_INTERVAL * round / rounds
    }

    /// Runs `produce` on another thread, `delay` into a wait of the sender bounded at 10 s,
    /// and returns how long after the producer began the wait returned.
    ///
    /// Panics unless the producer ended the wait. That needs no clock: a producer that
    /// forgets its wake leaves the sender to the bound, however quick the machine is.
    fn wake_gap(
        runtime: &tokio::runtime::Runtime,
        shared: &Arc<Shared>,
        wait: &rdx_host::media_primitives::sender_wait::EventWait,
        delay: Duration,
        produce: impl FnOnce(&Shared) + Send + 'static,
    ) -> Duration {
        let _timing = crate::direct_media::tests::exclusive_timing();
        let producer = Arc::clone(shared);
        let produced = std::thread::spawn(move || {
            std::thread::sleep(delay);
            let at = std::time::Instant::now();
            produce(&producer);
            at
        });
        let woken = runtime.block_on(async {
            let woken = wait.wait(tokio::time::sleep(Duration::from_secs(10))).await;
            matches!(
                woken,
                rdx_host::media_primitives::sender_wait::Woken::Producer
            )
        });
        let returned = std::time::Instant::now();
        let produced = produced.join().unwrap();
        assert!(woken, "a producer ended the wait");
        // A wake left over from before this wait would end it early and read as a gap of zero.
        returned
            .checked_duration_since(produced)
            .expect("the wait lasted until the producer produced")
    }

    /// Asserts that most of one producer's wakes reached the waiting sender within a
    /// quarter of the poll interval.
    ///
    /// A failure means this producer's wake no longer ends the sender's wait at once: the
    /// wait notices it at a timer's next tick, as a sender that polls every 2 ms would. A
    /// timer of the poll interval or longer leaves staggered wakes waiting anything up to
    /// its period, so about a quarter of them are this quick, not most. Whether the
    /// sender's own loop waits or polls is not seen here, only what a wake does to a wait.
    ///
    /// The median is judged, not the slowest wake, because now and then the scheduler runs
    /// a signalled thread a millisecond or more late. Of 6000 wakes on a Mac under light
    /// load the median took 73 µs and 99 % took under 300 µs, but 6 took 1 to 8 ms, and
    /// one such wake failed the earlier bound of 1 ms for every wake. The median of 10 in
    /// a row never passed 202 µs there, and a waiter that polled every 2 ms failed each of
    /// 200 runs with medians of 0.57 ms and more, so the bound lies between the two.
    fn assert_sooner_than_a_poll_could(producer: &str, mut gaps: Vec<Duration>) {
        gaps.sort_unstable();
        let median = gaps[gaps.len() / 2];
        assert!(
            median < POLL_INTERVAL / 4,
            "{producer}: the median wake took {median:?} of {gaps:?}"
        );
    }

    /// One of the sender's producers besides capture.
    struct Producer {
        /// Its name in a failure.
        name: &'static str,
        /// What its sender needs first. It runs before the wait, so that it cannot stand
        /// in for the producer's wake.
        prepare: fn(&Shared),
        /// What it does that wakes the sender.
        produce: fn(&Shared),
    }

    /// The producers besides capture. Each wake gets a sender of its own, since stop
    /// closes the others.
    const OTHER_PRODUCERS: [Producer; 3] = [
        Producer {
            name: "an input grant",
            prepare: |_| {},
            produce: |shared| shared.offer_grant([1; 24]),
        },
        Producer {
            name: "a new cursor shape",
            // The cursor is sampled only for a connected viewer that takes shapes.
            prepare: |shared| {
                let mut cursor = shared.cursor();
                cursor.viewer_support(true);
                cursor.connection_changed(true);
            },
            produce: |shared| {
                shared.tick_cursor(|_| Some((5, None)));
            },
        },
        Producer {
            name: "stop",
            prepare: |_| {},
            produce: |shared| shared.stop(),
        },
    ];

    #[test]
    fn every_other_producer_wakes_the_waiting_sender_sooner_than_a_poll_could() {
        const ROUNDS: u32 = 10;
        let runtime = current_thread();
        let mut gaps: [Vec<Duration>; OTHER_PRODUCERS.len()] = Default::default();
        // The producers take turns within a round, so a stall of the machine that spans
        // several wakes in a row does not fall on one producer alone.
        for round in 0..ROUNDS {
            for (index, producer) in OTHER_PRODUCERS.into_iter().enumerate() {
                let (shared, wait) = wakeable();
                (producer.prepare)(&shared);
                let delay = staggered(round, ROUNDS);
                let gap = wake_gap(&runtime, &shared, &wait, delay, producer.produce);
                gaps[index].push(gap);
            }
        }
        for (producer, gaps) in OTHER_PRODUCERS.into_iter().zip(gaps) {
            assert_sooner_than_a_poll_could(producer.name, gaps);
        }
    }

    #[test]
    fn the_latency_line_appends_host_stages_in_its_grammar() {
        let mut latency = SessionLatency {
            capture_fps: Some(120),
            ambiguous_posts: 4,
            ..SessionLatency::default()
        };
        latency.recv_to_post_dm.record(180);
        let line = stage_line(&latency.stages());
        assert_eq!(
            line,
            "ambiguous_posts=4 input_recv_to_post_dm_us count=1 p50=180 p90=180 max=180 \
             capture_fps=120"
        );
        assert_line_grammar(&line);
    }

    #[test]
    fn the_session_line_with_every_stage_at_worst_case_fits_os_log() {
        let latency = SessionLatency {
            capture_fps: Some(120),
            capture_early: Some(LatencySummary::default()),
            ..SessionLatency::default()
        };
        let stages = worst_case(latency.stages());
        for name in [
            "ambiguous_posts",
            "input_recv_to_post_dm_us",
            "capture_fps",
            "capture_early_us",
        ] {
            assert!(stages.iter().any(|(stage, _)| *stage == name), "{name}");
        }
        // rdx_video_log_latency writes these fields before the stages.
        let prefix = "capture_delivery_us count=1000000 p50=10000000 p90=10000000 max=10000000 \
            input_post_to_presentation_us count=1000000 p50=10000000 p90=10000000 \
            max=10000000 unmatched=1000000";
        let line = format!("{prefix} {}", stage_line(&stages));
        assert_line_grammar(&line);
        assert!(line.len() < 1000, "{} bytes: {line}", line.len());
    }

    #[test]
    fn the_direct_media_line_carries_the_section_11_4_stages_in_order_and_fits_os_log() {
        let stages = direct_stages(&direct_report());
        let names: Vec<_> = stages.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "dm_capture_to_encoded_us",
                "dm_queue_us",
                "dm_send_us",
                "dm_rtt_us",
                "dm_attempts",
                "dm_validated",
                "dm_presenting_ms",
                "dm_frames",
                "dm_reencodes",
                "dm_key_frames",
                "dm_forced_key_frames",
                "dm_recover_requests",
                "dm_host_drops",
                "dm_loss_events",
                "dm_recovered_frames",
                "dm_bytes_kb",
                "dm_parity_kb",
                "dm_bitrate_kbps",
                "dm_pace_mbps",
                "dm_constrained_ms",
                "dm_heartbeats",
                "dm_send_errors",
                "dm_input_items",
                "dm_input_backpressure",
                "dm_input_lane_offs",
                "dm_failures",
                "dm_last_reason",
            ]
        );
        assert!(names.iter().all(|name| is_stage_name(name)));
        let line = stage_line(&stages);
        assert!(line
            .starts_with("dm_capture_to_encoded_us count=1234567 p50=3750 p90=7500 max=9999999 "));
        for scalar in [
            "dm_bytes_kb=98765432",
            "dm_bitrate_kbps=25000",
            "dm_pace_mbps=300",
            "dm_heartbeats=42",
            "dm_reencodes=1234567",
            "dm_last_reason=22",
        ] {
            assert!(line.contains(scalar), "{scalar} in {line}");
        }
        assert!(
            line.len() < 900,
            "{} bytes: os_log keeps about 1 KB",
            line.len()
        );

        // The bench tells a Direct media line by its names' `dm_` prefix.
        let has_dm_stage = |line: String| line.split(' ').any(|token| token.starts_with("dm_"));
        let mut latency = SessionLatency::default();
        assert!(!has_dm_stage(stage_line(&latency.stages())));
        latency.direct = Some(direct_report());
        assert!(
            !has_dm_stage(stage_line(&latency.stages())),
            "today's line keeps its length"
        );
    }

    #[test]
    fn the_second_dm_line_counts_forced_key_frames_by_source() {
        let report = keyed_report();
        assert_eq!(
            stage_line(&direct_key_stages(&report)),
            "dm_rk_frame_lost=1 dm_rk_frame_gap=2 dm_rk_decode_error=3 \
             dm_rk_decode_backlog=4 dm_rk_stream_error=5 dm_unpause_keys=6 \
             dm_consent_pauses=7 dm_drop_keys=8 dm_bottleneck_cuts=9 dm_start_keys=10 \
             dm_oversize_keys=11 dm_nacks=12 dm_nack_unheld=13 dm_retx_shards=14"
        );
        let mut latency = SessionLatency::default();
        assert!(latency.direct_lines().is_empty());
        latency.direct = Some(report);
        latency.direct_started_us = Some(5_000_000);
        let lines = latency.direct_lines();
        assert_eq!(
            lines,
            [
                stage_line(&direct_stages(latency.direct.as_ref().unwrap())),
                stage_line(&direct_key_stages(latency.direct.as_ref().unwrap())),
            ],
            "today's dm_ line first, unchanged, then the key-frame line"
        );
    }

    /// Size composition (quality controls, "Host actuators"): a session that settled
    /// `quality` gives the viewport policy the viewer's box under native × the scale, per
    /// axis, and reports the capture the main thread applies only once it applies it; the
    /// display alone reports native's fit. A session that did not settle `quality` gives the
    /// policy the viewer's own box and reports nothing.
    #[cfg(feature = "public-session")]
    #[test]
    fn a_quality_session_composes_the_viewers_box_with_the_scale_and_reports_what_is_applied() {
        use rdx_direct_media::host::Capture;
        let settled = |names: &[&str]| {
            let shared = std::sync::Arc::new(Shared::default());
            let names = names.iter().map(|name| name.to_string()).collect();
            let _ = shared.settle_direct_features(&rdx_session::Features::new(names).unwrap());
            shared
        };
        let window = viewport::encode(Viewport::Pixels {
            width: 2560,
            height: 1440,
        });
        let native = Capture {
            native_width: 3456,
            native_height: 2234,
            ..Default::default()
        };

        let shared = settled(&["viewport", "quality"]);
        shared.note_display(3456, 2234);
        assert_eq!(
            shared.take_quality_capture(),
            Some(Capture {
                fit_width: 3456,
                fit_height: 2234,
                width: 3456,
                height: 2234,
                ..native
            }),
            "capture before any box"
        );
        assert_eq!(shared.viewport_due(), None);
        shared.set_quality_scale(500);
        shared.receive_direct_control(&window).unwrap();
        assert_eq!(shared.take_quality_capture(), None, "nothing applied yet");
        assert_eq!(
            shared.viewport_due(),
            Some(Viewport::Pixels {
                width: 1728,
                height: 1117
            })
        );
        assert_eq!(
            shared.take_quality_capture(),
            Some(Capture {
                fit_width: 2226,
                fit_height: 1440,
                width: 1728,
                height: 1116,
                ..native
            })
        );
        shared.note_display(3456, 2234);
        assert_eq!(shared.take_quality_capture(), None, "the same display");

        // A resize waiting out its settle time is undone by a scale that composes the new
        // window back to the box in force: no size changes, and the new window's fit is
        // reported at once.
        let shared = settled(&["viewport", "quality"]);
        shared.note_display(3456, 2234);
        let in_force = Viewport::Pixels {
            width: 1728,
            height: 1117,
        };
        shared
            .receive_direct_control(&viewport::encode(in_force))
            .unwrap();
        assert_eq!(shared.viewport_due(), Some(in_force));
        let _ = shared.take_quality_capture();
        shared.receive_direct_control(&window).unwrap();
        shared.set_quality_scale(500);
        assert_eq!(
            shared.take_quality_capture(),
            Some(Capture {
                fit_width: 2226,
                fit_height: 1440,
                width: 1728,
                height: 1116,
                ..native
            }),
            "the resized window's fit"
        );
        assert_eq!(shared.viewport_due(), None, "the resize is withdrawn");

        let shared = settled(&["viewport"]);
        shared.note_display(3456, 2234);
        shared.set_quality_scale(500);
        shared.receive_direct_control(&window).unwrap();
        assert_eq!(
            shared.viewport_due(),
            Some(Viewport::Pixels {
                width: 2560,
                height: 1440
            })
        );
        assert_eq!(shared.take_quality_capture(), None);
    }

    /// "The host a third numbers-only `dm_` line" (quality controls, "Stats and reasons"):
    /// a session that settled `quality` writes its policy's totals after the two lines,
    /// which keep their place and content; a session that did not writes no third line.
    /// `dm_q_mode` is 1 for manual and 0 for auto.
    #[test]
    fn a_quality_session_writes_a_third_dm_line_of_its_policys_totals_and_no_other_session_does() {
        let mut report = keyed_report();
        report.host.quality = rdx_direct_media::host::QualityStats {
            manual: true,
            size_downs: 3,
            size_ups: 2,
            fps_changes: 5,
            reverts: 1,
            limited_ms: 61_234,
            last_reason: 4,
        };
        let mut latency = SessionLatency {
            direct: Some(report.clone()),
            ..Default::default()
        };
        let today = latency.direct_lines();
        assert_eq!(today.len(), 2, "no quality, no third line");

        report.quality = true;
        latency.direct = Some(report.clone());
        let lines = latency.direct_lines();
        assert_eq!(lines[..2], today[..], "the two lines are unchanged");
        assert_eq!(
            lines[2..],
            [
                "dm_q_mode=1 dm_q_size_downs=3 dm_q_size_ups=2 dm_q_fps_changes=5 \
              dm_q_reverts=1 dm_q_limited_ms=61234 dm_q_last_reason=4"
            ]
        );
        report.host.quality.manual = false;
        latency.direct = Some(report);
        assert!(latency.direct_lines()[2].starts_with("dm_q_mode=0 "));
    }

    /// "A peerless host session writes the existing `dm_` lines and ... plus the scalars
    /// `dm_peerless`, `dm_paths_offered`, `dm_path_class` (as a number), `dm_grants_sent` and
    /// `dm_upgrades`." The bench parses the existing names by place and by name, so the new
    /// ones only follow them, and a session beside a WebRTC peer writes none. `dm_companion`
    /// follows those: 1 when the session's last encoding session had its companion, `dm_cavlc` after it: 1
    /// when that session took CAVLC (docs/direct.md §8.1), `dm_nv12`: 1 when its newest encode took NV12 from
    /// capture (§8.2), and `dm_codec` last: the wire id of the codec the host answered with, 0 before an answer
    /// (§3.4).
    #[test]
    fn a_session_without_a_peer_appends_its_scalars_to_the_second_dm_line_and_one_with_a_peer_none()
    {
        let names = |report: &DirectReport| {
            let stages = direct_key_stages(report);
            stages.iter().map(|(name, _)| *name).collect::<Vec<_>>()
        };
        let mut report = keyed_report();
        let beside_a_peer = names(&report);
        assert_eq!(beside_a_peer.last(), Some(&"dm_retx_shards"));

        report.host.path_class = 3;
        report.host.upgrades = 2;
        report.peerless = Some(crate::direct_media::Peerless {
            paths_offered: 4,
            grants_sent: 1_234_567,
        });
        let without_a_peer = names(&report);
        assert_eq!(without_a_peer[..beside_a_peer.len()], beside_a_peer[..]);
        assert_eq!(
            without_a_peer[beside_a_peer.len()..],
            [
                "dm_peerless",
                "dm_paths_offered",
                "dm_path_class",
                "dm_grants_sent",
                "dm_upgrades",
                "dm_companion",
                "dm_cavlc",
                "dm_nv12",
                "dm_codec"
            ]
        );
        let line = stage_line(&direct_key_stages(&report));
        assert!(
            line.ends_with(
                "dm_peerless=1 dm_paths_offered=4 dm_path_class=3 dm_grants_sent=1234567 \
                 dm_upgrades=2 dm_companion=0 dm_cavlc=0 dm_nv12=0 dm_codec=0"
            ),
            "no encoder, no companion, no CAVLC, no NV12: {line}"
        );
        report.encoder = Some(rdx_host::direct_encoder::EncoderStats {
            companion: true,
            ..Default::default()
        });
        let line = stage_line(&direct_key_stages(&report));
        assert!(
            line.ends_with(" dm_upgrades=2 dm_companion=1 dm_cavlc=0 dm_nv12=0 dm_codec=0"),
            "{line}"
        );
        report.encoder = Some(rdx_host::direct_encoder::EncoderStats {
            cavlc: true,
            ..Default::default()
        });
        let line = stage_line(&direct_key_stages(&report));
        assert!(
            line.ends_with(" dm_companion=0 dm_cavlc=1 dm_nv12=0 dm_codec=0"),
            "{line}"
        );
        report.encoder = Some(rdx_host::direct_encoder::EncoderStats {
            nv12: true,
            ..Default::default()
        });
        let line = stage_line(&direct_key_stages(&report));
        assert!(line.ends_with(" dm_cavlc=0 dm_nv12=1 dm_codec=0"), "{line}");
        report.host.codec = Some(rdx_direct_media::VideoCodec::Hevc);
        let line = stage_line(&direct_key_stages(&report));
        assert!(line.ends_with(" dm_nv12=1 dm_codec=2"), "{line}");
        assert_line_grammar(&line);
        assert!(
            stage_line(&worst_case(direct_key_stages(&report))).len() < 1000,
            "os_log keeps about 1 KB"
        );
    }

    /// "The totals `dm_display_switches`, `dm_display_fallbacks` and `dm_picture_gen`" (the
    /// display-switch design, section 8): a session that settled `displays` appends them
    /// after the peerless scalars, and any other writes none.
    #[test]
    fn a_session_that_switched_displays_appends_its_totals_to_the_second_dm_line() {
        let mut report = keyed_report();
        report.peerless = Some(crate::direct_media::Peerless::default());
        let line = stage_line(&direct_key_stages(&report));
        assert!(!line.contains("dm_display"), "{line}");
        report.displays = Some(rdx_host::display_switch::DisplayTotals {
            switches: 7,
            fallbacks: 2,
            picture_gen: 9,
        });
        let line = stage_line(&direct_key_stages(&report));
        assert!(
            line.ends_with(
                " dm_nv12=0 dm_codec=0 dm_display_switches=7 dm_display_fallbacks=2 dm_picture_gen=9"
            ),
            "{line}"
        );
        assert_line_grammar(&line);
        assert!(
            stage_line(&worst_case(direct_key_stages(&report))).len() < 1000,
            "os_log keeps about 1 KB"
        );
    }

    /// The sound lane's line (the Direct audio design, §7, the plan's capture age, and its
    /// split at the callback for issue 171): its names in order, which the bench reads, in a
    /// session that ran a lane, and no line in one that ran none. `dm_audio_source` says which
    /// capture gave the sound (issue 171: 1 ScreenCaptureKit, 2 the Core Audio tap), and only
    /// from a host that said.
    #[test]
    fn the_sound_lines_scalars_come_only_from_a_session_that_ran_a_lane() {
        let mut report = keyed_report();
        assert!(direct_audio_stages(&report).is_empty());
        let summary = |p50_us| LatencySummary {
            count: 4_321,
            p50_us,
            p90_us: p50_us * 2,
            max_us: p50_us * 3,
        };
        report.audio = Some(crate::direct_media::AudioReport {
            sent: 9_876,
            dropped: 15,
            pauses: 4,
            encoder_errors: 3,
            would_block: 6,
            send_failed: 2,
            over_budget: 1,
            no_attempt: 3,
            encode: summary(150),
            capture_age: summary(51_000),
            callback_age: summary(31_000),
            mailbox: summary(400),
            ended_by: None,
            source: 0,
        });
        let line = stage_line(&direct_audio_stages(&report));
        assert!(
            !line.contains("dm_audio_source"),
            "a host that did not say: {line}"
        );
        if let Some(audio) = report.audio.as_mut() {
            audio.source = 2;
        }
        let line = stage_line(&direct_audio_stages(&report));
        assert_eq!(
            line,
            "dm_audio_encode_us count=4321 p50=150 p90=300 max=450 \
             dm_audio_capture_age_us count=4321 p50=51000 p90=102000 max=153000 \
             dm_audio_callback_age_us count=4321 p50=31000 p90=62000 max=93000 \
             dm_audio_mailbox_us count=4321 p50=400 p90=800 max=1200 \
             dm_audio_sent=9876 dm_audio_dropped=15 dm_audio_pauses=4 dm_audio_encoder_errors=3 \
             dm_audio_would_block=6 dm_audio_send_failed=2 dm_audio_over_budget=1 \
             dm_audio_no_attempt=3 dm_audio_source=2"
        );
    }

    fn test_context(shared: Arc<Shared>) -> Box<Context> {
        Box::new(Context {
            shared,
            worker: thread::spawn(|| Ok(())),
            input: RefCell::new(MainInput::Waiting),
            input_failure: RefCell::new(None),
            displays: RefCell::default(),
            library_max_fps: 0,
        })
    }

    fn context_ptr(context: &Context) -> *mut c_void {
        (context as *const Context).cast_mut().cast()
    }

    #[test]
    fn closed_input_takes_no_grant_and_closes_at_the_next_tick() {
        let shared = Shared::default();
        shared.close_input();
        shared.offer_grant([1; 24]);
        assert!(shared.input.lock().unwrap().grant.is_none());
        let mut input = MainInput::Waiting;
        assert_eq!(input.tick(&shared, None), Ok(()));
        assert!(matches!(input, MainInput::Closed { .. }));
    }

    #[test]
    fn input_stops_before_geometry_without_native_operations() {
        let shared = Shared::default();
        shared.stop();
        let mut input = MainInput::Waiting;
        assert_eq!(input.tick(&shared, None), Ok(()));
        assert!(matches!(
            input,
            MainInput::Closed {
                cleanup_uncertain: false
            }
        ));
        assert!(!input.close());
    }

    #[test]
    fn the_pixel_callback_matches_posts_to_its_sample_and_asks_capture_for_no_bytes() {
        let shared = Arc::new(Shared::default());
        shared.pixel_callback.store(true, Ordering::Release);
        shared.latency().posted(100_000);
        assert_eq!(
            pixel_sample(frame_context(&shared), std::ptr::null_mut(), 200_000),
            0
        );
        assert_eq!(shared.latency().post_to_presentation.summary().count, 1);
        assert!(shared.latency().pending_posts.is_empty());
        assert!(!shared.stopping.load(Ordering::Acquire));
    }

    #[test]
    fn the_pixel_callback_feeds_the_direct_encoder_and_wakes_the_worker_while_it_runs() {
        let runtime = current_thread();
        let (shared, wait) = wakeable();
        let encoder = Arc::new(crate::direct_media::tests::FakeEncoder::default());
        shared.direct.install(encoder.clone());
        shared.pixel_callback.store(true, Ordering::Release);
        let pixels = std::ptr::NonNull::<u8>::dangling().as_ptr().cast();
        assert_eq!(pixel_sample(frame_context(&shared), pixels, 500), 0);
        assert!(
            !woke(&wait, &runtime),
            "the stopped encoder only keeps the newest buffer"
        );
        shared.direct.set_running(true);
        assert_eq!(pixel_sample(frame_context(&shared), pixels, 600), 0);
        assert!(woke(&wait, &runtime), "the refresh schedule re-arms");
        assert_eq!(encoder.take(), ["submit 500", "running true", "submit 600"]);
        assert_eq!(shared.latency().post_to_presentation.summary().count, 0);
        assert!(!shared.stopping.load(Ordering::Acquire));
    }

    fn frame_context(shared: &Arc<Shared>) -> *mut c_void {
        Arc::as_ptr(shared).cast_mut().cast()
    }
}
