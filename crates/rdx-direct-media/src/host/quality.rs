//! The host's quality policy (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`,
//! "Auto policy" and "Sound on a poor connection"): a pure module beside `bitrate.rs`, on the
//! controller's clock, so that the simulator drives it. It reads the newest QUALITY_REQUEST,
//! the capture the owner applied and the controller's signals, and gives the transport's
//! [`Limits`], [`HostAction::SetQuality`], [`HostAction::SetAudioPoint`] and
//! [`HostAction::QualityState`].
//!
//! The policy does nothing until [`QualityPolicy::enable`]: a session that did not settle
//! `quality` keeps step 1's transport exactly ([`Limits::STEP1`]), and no quality action is
//! ever given for it.
//!
//! Sizes. `SetQuality::long_edge_permille` is in permille of the display's NATIVE long edge,
//! the unit of the request's `scale_permille`: the owner fits native into
//! `min(viewport box, native × long_edge_permille / 1000)` per axis with the same fit it
//! applies to the viewport box (`rdx_capture_size_for_viewport`), so the floor, the level
//! limits and the no-upscale rule hold whatever the policy asks. Auto's top rung asks the
//! request's scale itself; its lower rungs ask the permille of the rung's long edge, a
//! fraction of the fitted long edge, rounded up.
//!
//! A report can only lower: it adds conditions and bounds, never a ceiling, a rate or a size,
//! and one older than QUALITY_REPORT_FRESH counts as absent. A request's `max_bitrate` is the
//! one thing a viewer sends that can raise: the bitrate ceiling, above BITRATE_CEILING up to
//! what the path carries (issue #166), and never past the host's other bounds.

use std::collections::VecDeque;
use std::ops::Deref;

use super::HostAction;
use crate::consts::*;
use rdx_input::quality::{
    Change, Condition, Reason, Report, Request, SoundPoint, State, TailscaleRoute,
};

const SIZE_LADDER_CAP: usize = 2 + QUALITY_SIZE_RUNGS.len();
const FPS_LADDER_CAP: usize = 1 + QUALITY_FPS_RUNGS.len();

/// Scales per-megapixel bitrate thresholds down when frame rate is capped below 60 fps
/// (`(fps / 60)^0.7`, capped at 1.0 for >= 60 fps) so dropping 60 -> 30 fps relieves
/// `bandwidth_limited` instead of immediately triggering resolution shrinkage too.
fn fps_bps_scale(fps: u8) -> f64 {
    (f64::from(fps.min(60)) / 60.0).powf(0.7).clamp(0.38, 1.0)
}

/// Stack-backed ladder of at most `N` rungs, avoiding per-tick `Vec` allocations.
#[derive(Clone, Copy, Debug)]
struct StackLadder<T, const N: usize> {
    items: [T; N],
    len: usize,
}

impl<T: Copy + Default, const N: usize> StackLadder<T, N> {
    fn from_one(first: T) -> Self {
        let mut items = [T::default(); N];
        items[0] = first;
        Self { items, len: 1 }
    }

    fn push(&mut self, value: T) {
        debug_assert!(self.len < N, "ladder capacity exceeded");
        if self.len < N {
            self.items[self.len] = value;
            self.len += 1;
        }
    }
}

impl<T, const N: usize> Deref for StackLadder<T, N> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.items[..self.len]
    }
}

/// The capture as the owner applied it ([`super::HostController::set_capture`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capture {
    /// The display's native pixels.
    pub native_width: u32,
    pub native_height: u32,
    /// Native fitted into the viewport box by the owner's fit, without the quality scale:
    /// native itself when the session has no viewport box.
    pub fit_width: u32,
    pub fit_height: u32,
    /// What is captured now.
    pub width: u32,
    pub height: u32,
    /// The capture's sampling rate, 0 when unknown (then taken as the top frame-rate rung).
    pub rate_hz: u32,
}

impl Capture {
    fn native_long(&self) -> u32 {
        self.native_width.max(self.native_height)
    }

    fn fit_long(&self) -> u32 {
        match self.fit_width.max(self.fit_height) {
            0 => self.native_long(),
            fit => fit.min(self.native_long()),
        }
    }

    fn fit_area(&self) -> f64 {
        match (self.fit_width, self.fit_height) {
            (0, _) | (_, 0) => f64::from(self.native_width) * f64::from(self.native_height),
            (width, height) => f64::from(width) * f64::from(height),
        }
    }

    fn megapixels(&self) -> f64 {
        f64::from(self.width) * f64::from(self.height) / 1e6
    }

    /// The host's healthy floor of the long edge: QUALITY_FLOOR_LONG_EDGE (960 px), or the display's when smaller.
    fn floor_long(&self) -> u32 {
        QUALITY_FLOOR_LONG_EDGE.min(self.native_long())
    }

    /// Congestion floor of the long edge under severe bandwidth pressure (< 1.5 Mbps): 640 px, or native when smaller.
    fn congested_floor_long(&self) -> u32 {
        QUALITY_CONGESTED_FLOOR_LONG_EDGE.min(self.native_long())
    }

    fn rate(&self) -> u32 {
        match self.rate_hz {
            0 => u32::from(QUALITY_FPS_RUNGS[0]),
            rate => rate,
        }
    }

    /// Megapixels at a long edge of `long`, with the fit's aspect.
    fn megapixels_at(&self, long: u32) -> f64 {
        let scale = f64::from(long) / f64::from(self.fit_long().max(1));
        self.fit_area() * scale * scale / 1e6
    }

    fn is_usable(&self) -> bool {
        self.native_width > 0 && self.native_height > 0 && self.width > 0 && self.height > 0
    }
}

/// The transport's bounds for one session: step 1's, or a `quality` session's ("Controls",
/// "Floors", "Auto policy").
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Limits {
    pub bitrate_floor: u32,
    pub pace_min: u64,
    /// The priority's share of what the path carries, or of the person's ceiling when one is asked
    /// ([`Limits::ceiling_on`]).
    pub ceiling_factor: f64,
    /// The person's ceiling, the request's `max_bitrate`, in place of BITRATE_CEILING (issue #166): above it, it
    /// raises the ceiling up to what the path carries; below it, it lowers it, as `ceiling_cap` does too.
    pub ceiling_raise: Option<u32>,
    /// A ceiling below that share: the request's `max_bitrate`, and in auto a relayed or
    /// metered path's.
    pub ceiling_cap: Option<u32>,
    /// A new attempt's first target.
    pub start_bps: u32,
    pub max_qp: u8,
    pub max_qp_constrained: u8,
    /// Whether a constrained path raises the quantiser cap.
    pub constrained_cap: bool,
    /// The non-key FEC ratio's floor; 0 is §7.2's table alone.
    pub fec_floor: f64,
    /// The key frame at a size change carries at least this r; 0 for no such rule.
    pub switch_key_fec: f64,
}

impl Limits {
    /// Step 1's transport, unchanged.
    pub const STEP1: Self = Self {
        bitrate_floor: BITRATE_FLOOR,
        pace_min: PACE_MIN,
        ceiling_factor: 1.0,
        ceiling_cap: None,
        ceiling_raise: None,
        start_bps: BITRATE_START,
        max_qp: MAX_QP,
        max_qp_constrained: MAX_QP_CONSTRAINED,
        constrained_cap: true,
        fec_floor: 0.0,
        switch_key_fec: 0.0,
    };

    /// The bitrate ceiling these bounds give on a path that carries at most `path_max` (§7.7), under the caps and
    /// never below the floor. With no ceiling asked it is the priority's share of `path_max` held to
    /// BITRATE_CEILING (issue #166), so a low priority keeps the default on a path that carries twice it. With one
    /// asked it is the priority's share of the ask within `path_max`, so a lower priority still takes less than
    /// the ask: a share of a path that carries a gigabit would stand above most asks and change nothing.
    pub fn ceiling_on(&self, path_max: u32) -> u32 {
        let share = |of: u32| (f64::from(of) * self.ceiling_factor) as u32;
        let ceiling = match self.ceiling_raise {
            Some(asked) => share(asked.min(path_max)),
            None => share(path_max).min(BITRATE_CEILING),
        };
        self.ceiling_cap
            .map_or(ceiling, |cap| ceiling.min(cap))
            .max(self.bitrate_floor)
    }
}

/// The person's settings of the newest request, as the policy reads them ("Controls").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preference {
    /// The person chooses the size; otherwise the policy does, below `scale_permille`.
    pub manual: bool,
    pub scale_permille: u16,
    /// 0 (performance) to 4 (quality): a row of the priority table in both modes.
    pub priority: u8,
    /// 0 for none.
    pub max_fps: u8,
    /// 0 for none.
    pub max_bitrate_kbps: u32,
    pub sound_may_reduce: bool,
    pub network_expensive: bool,
    pub network_constrained: bool,
}

/// The spec's defaults: auto at full scale, priority 2, no limits. Sound stays full until a
/// request allows less.
impl Default for Preference {
    fn default() -> Self {
        Self {
            manual: false,
            scale_permille: rdx_input::quality::MAX_SCALE_PERMILLE,
            priority: 2,
            max_fps: 0,
            max_bitrate_kbps: 0,
            sound_may_reduce: false,
            network_expensive: false,
            network_constrained: false,
        }
    }
}

impl Preference {
    /// A decoded request is inside its wire ranges; the clamps keep the policy inside its tables
    /// whatever it is given.
    pub fn from_request(request: &Request) -> Self {
        use rdx_input::quality::{MAX_FPS, MAX_PRIORITY, MAX_SCALE_PERMILLE, MIN_SCALE_PERMILLE};
        Self {
            manual: request.manual,
            scale_permille: request
                .scale_permille
                .clamp(MIN_SCALE_PERMILLE, MAX_SCALE_PERMILLE),
            priority: request.priority.min(MAX_PRIORITY),
            max_fps: request.max_fps.min(MAX_FPS),
            max_bitrate_kbps: request.max_bitrate_kbps,
            sound_may_reduce: request.sound_may_reduce,
            network_expensive: request.network_expensive,
            network_constrained: request.network_constrained,
        }
    }

    fn row(&self) -> usize {
        usize::from(self.priority.min(4))
    }
}

/// A size reduction the policy gave (`SetQuality` with a smaller long edge) that the owner has not applied yet:
/// the capture size it replaces, and when the policy stops waiting for it (QUALITY_SWITCH_WAIT).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reduction {
    pub from: (u32, u32),
    pub until: i64,
}

/// The controller's signals at one evaluation ("Auto policy", Inputs), on its clock.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Inputs {
    /// Controller clock, microseconds.
    pub now_us: i64,
    /// Frames submitted minus re-encodes since the session began. The activity is the larger of their growth and
    /// that of the encoder's count of captures ([`QualityPolicy::encoder_load`]), which the macOS and Windows hosts
    /// both report; the frames alone stand for a host that reports none.
    pub changed_captures: u64,
    /// The media path class (`PathClass::code`), 0 for none yet.
    pub path_class: u8,
    /// The running attempt's signals once it validated; None between attempts.
    pub live: Option<Live>,
}

/// One validated attempt's signals.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Live {
    /// The media bitrate target (§7.7).
    pub target_bps: u32,
    /// A decrease or a carry-cap clamp in the last 3 s (`bitrate.rs`).
    pub limited: bool,
    /// The carry cap `pace / (1 + r)` (§7.3).
    pub carry_cap_bps: u64,
    /// The constrained state (§7.7).
    pub constrained: bool,
    /// p_level (§7.2) and the non-key FEC ratio r in effect.
    pub p_level: f64,
    pub fec_ratio: f64,
    /// Jitter J (`bitrate.rs`), microseconds.
    pub jitter_us: i64,
    /// Capture to encoded, p90 over the last 2 s of the encodes that measure the encoder (the opening of an encoder
    /// session and the captures that waited for it left out), each less the time its capture waited at the closed
    /// admission gate, and none for an encode that no capture waited behind, microseconds.
    pub capture_to_encoded_p90_us: i64,
    /// The median of the same encode times, an encode that no capture waited behind included: the encoder's typical
    /// encode. 0 with fewer than QUALITY_HOST_BUSY_MIN_ENCODES of them, microseconds.
    pub encode_p50_us: i64,
    /// When the encoder session in use opened, by the output of its first encode, controller clock; None before
    /// the attempt's first encode. The replaced captures are judged from it on (`host_busy`).
    pub encoder_opened_us: Option<i64>,
    /// The newest decode-backlog key request (RECOVER reason 4), controller clock.
    pub decode_backlog_at_us: Option<i64>,
    pub max_qp: u8,
    pub ceiling_bps: u32,
    /// The most the attempt's path carries, by its datagram size: what a person's ceiling raises it to at most.
    pub path_ceiling_bps: u32,
}

/// The policy's totals, for the host's `dm_q_` line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QualityStats {
    pub manual: bool,
    pub size_downs: u64,
    pub size_ups: u64,
    pub fps_changes: u64,
    pub reverts: u64,
    /// Time `limited` held, ms.
    pub limited_ms: u64,
    /// The wire number of the last change's reason.
    pub last_reason: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Actuator {
    Size,
    Fps,
}

/// A step-up not yet past its revert window, and the condition of the step-down it undid.
#[derive(Clone, Copy, Debug)]
struct Probe {
    at: i64,
    actuator: Actuator,
    cause: Condition,
}

/// What held at one evaluation.
#[derive(Clone, Copy, Debug, Default)]
struct Signals {
    decoder_slow: bool,
    presenter_slow: bool,
    host_busy: bool,
    /// `limited` with the target below the down threshold, not yet held.
    bandwidth_pressure: bool,
    bandwidth_limited: bool,
    /// `bandwidth_limited` has held QUALITY_LOSS_SIZE_OVERRIDE.
    bandwidth_long: bool,
    relayed: bool,
    peer_relayed: bool,
    lossy: bool,
    high_jitter: bool,
    active: bool,
    p_level: f64,
}

impl Signals {
    /// The first condition that holds, in the spec's order.
    fn condition(&self, preference: &Preference) -> Condition {
        if self.decoder_slow || self.presenter_slow {
            Condition::ViewerBusy
        } else if self.host_busy {
            Condition::HostBusy
        } else if self.bandwidth_limited {
            Condition::BandwidthLimited
        } else if self.relayed {
            Condition::Relayed
        } else if preference.network_expensive || preference.network_constrained {
            Condition::Metered
        } else if self.lossy {
            Condition::Lossy
        } else if self.high_jitter {
            Condition::HighJitter
        } else {
            Condition::Good
        }
    }

    /// Whether the condition a step-down answered holds again.
    fn holds(&self, cause: Condition) -> bool {
        match cause {
            Condition::ViewerBusy => self.decoder_slow,
            Condition::HostBusy => self.host_busy,
            Condition::BandwidthLimited => self.bandwidth_limited,
            _ => false,
        }
    }
}

/// A development build (`RDX_BUILD_CHANNEL=development`, as `rdx_protocol::CHANNEL` reads it). Only there does a
/// reported relayed route give `relayed` on a path that is not Tailscale: a session learns no route itself, so the
/// one route a report carries is the viewer's `route` fault, which development builds have, on whatever path the
/// session took (CONTRACTS.md, unit q7).
fn is_development_build() -> bool {
    option_env!("RDX_BUILD_CHANNEL") == Some("development")
}

/// Cumulative counts with their times, kept for one window.
#[derive(Debug, Default)]
struct Window {
    samples: VecDeque<(i64, u64, u64)>,
}

impl Window {
    fn push(&mut self, now: i64, first: u64, second: u64, span: i64) {
        self.samples.push_back((now, first, second));
        while self.samples.len() > 1
            && self
                .samples
                .get(1)
                .is_some_and(|(at, _, _)| now - at >= span)
        {
            self.samples.pop_front();
        }
    }

    /// The growth of both counts over the window.
    fn growth(&self) -> (u64, u64) {
        self.growth_since(i64::MIN)
    }

    /// The growth of both counts over the window from its first sample at or after `since`.
    fn growth_since(&self, since: i64) -> (u64, u64) {
        let first = self.samples.iter().find(|(at, _, _)| *at >= since);
        match (first, self.samples.back()) {
            (Some(first), Some(last)) => (
                last.1.saturating_sub(first.1),
                last.2.saturating_sub(first.2),
            ),
            _ => (0, 0),
        }
    }
}

/// The policy of one session.
#[derive(Debug)]
pub(crate) struct QualityPolicy {
    enabled: bool,
    /// The session settled `audio` and the host shares sound.
    audio_shared: bool,
    preference: Preference,
    serial: u16,
    /// A request changed the preference since the last evaluation.
    request_changed: bool,
    report: Option<(i64, Report)>,
    host_tailscale_route: Option<TailscaleRoute>,
    decode_busy_reports: usize,
    present_busy_reports: usize,
    present_ok_since: Option<i64>,
    /// `viewer_busy`'s frame-rate cap for the display.
    display_cap: Option<u8>,
    /// The frame rate in force when the display's cap came.
    fps_before_display_cap: u8,
    capture: Option<Capture>,
    encoder_raw: (u64, u64),
    encoder_total: (u64, u64),
    /// When the encoder's counts last came.
    encoder_load_at: Option<i64>,
    /// The encoder's submitted count, less what it grew by across gaps in the reports: the activity's count.
    encoder_captured: u64,
    encoder: Window,
    activity: Window,
    size_rung: usize,
    fps_rung: usize,
    last_eval: Option<i64>,
    last_step_down: i64,
    last_auto_change: i64,
    /// The newest evaluation at which bandwidth, the host or the viewer held the picture back.
    last_bad: i64,
    last_constrained: i64,
    bandwidth_since: Option<i64>,
    /// When sustained severe congestion (`target_bps < QUALITY_CONGESTED_BELOW_BPS`) began.
    congested_since: Option<i64>,
    probe: Option<Probe>,
    /// The conditions of the step-downs in force, newest last.
    down_causes: Vec<Condition>,
    dwell: i64,
    last_revert: i64,
    size_changes: VecDeque<i64>,
    /// The newest SetQuality: (long_edge_permille, max_fps).
    emitted: (u16, u8),
    pending_size_at: Option<i64>,
    /// The pending size is a reduction from this capture size.
    pending_from: Option<(u32, u32)>,
    switch: bool,
    limits: Limits,
    last_live: Option<Live>,
    change_now: Option<(Change, Reason)>,
    last_change: (Change, Reason, i64),
    condition: Condition,
    /// `relayed` held at the newest evaluation.
    relayed: bool,
    sound: SoundPoint,
    reduce_since: Option<i64>,
    pause_since: Option<i64>,
    restore_since: Option<i64>,
    sent: Option<(i64, State)>,
    actions: VecDeque<HostAction>,
    stats: QualityStats,
}

impl Default for QualityPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            audio_shared: false,
            preference: Preference::default(),
            serial: 0,
            request_changed: false,
            report: None,
            host_tailscale_route: None,
            decode_busy_reports: 0,
            present_busy_reports: 0,
            present_ok_since: None,
            display_cap: None,
            fps_before_display_cap: QUALITY_FPS_RUNGS[0],
            capture: None,
            encoder_raw: (0, 0),
            encoder_total: (0, 0),
            encoder_load_at: None,
            encoder_captured: 0,
            encoder: Window::default(),
            activity: Window::default(),
            size_rung: 0,
            fps_rung: 0,
            last_eval: None,
            last_step_down: i64::MIN / 2,
            last_auto_change: i64::MIN / 2,
            last_bad: i64::MIN / 2,
            last_constrained: i64::MIN / 2,
            bandwidth_since: None,
            congested_since: None,
            probe: None,
            down_causes: Vec::new(),
            dwell: QUALITY_DWELL,
            last_revert: i64::MIN / 2,
            size_changes: VecDeque::new(),
            emitted: (rdx_input::quality::MAX_SCALE_PERMILLE, 0),
            pending_size_at: None,
            pending_from: None,
            switch: false,
            limits: Limits::STEP1,
            last_live: None,
            change_now: None,
            last_change: (Change::None, Reason::None, i64::MIN / 2),
            condition: Condition::Good,
            relayed: false,
            sound: SoundPoint::Full,
            reduce_since: None,
            pause_since: None,
            restore_since: None,
            sent: None,
            actions: VecDeque::new(),
            stats: QualityStats::default(),
        }
    }
}

impl QualityPolicy {
    /// The session settled `quality`: from here the policy runs and the transport takes a
    /// `quality` session's bounds.
    pub fn enable(&mut self) {
        if !self.enabled {
            self.enabled = true;
            let route = self.fused_tailscale_route(None, 0);
            let signals = Signals {
                relayed: route == Some(TailscaleRoute::Relayed),
                peer_relayed: route == Some(TailscaleRoute::PeerRelay),
                ..Signals::default()
            };
            self.limits = self.compute_limits(&signals, 1);
        }
    }

    pub fn set_host_tailscale_route(&mut self, route: Option<TailscaleRoute>) {
        self.host_tailscale_route = route;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// The session settled `audio` and the host shares sound. Without it the policy's sound
    /// point stays full and is never sent. Every change starts the point over at full, as
    /// the owner of the sound lane does, also when no step ran between two changes.
    pub fn set_audio(&mut self, shared: bool) {
        if shared != self.audio_shared {
            self.sound = SoundPoint::Full;
            self.reduce_since = None;
            self.pause_since = None;
            self.restore_since = None;
        }
        self.audio_shared = shared;
    }

    /// The newest QUALITY_REQUEST, received at `now_us`.
    pub fn request(&mut self, request: Request, now_us: i64) {
        let preference = Preference::from_request(&request);
        if preference.manual != self.preference.manual {
            self.size_rung = 0;
            self.fps_rung = 0;
            self.probe = None;
            self.down_causes.clear();
            self.display_cap = None;
        }
        self.request_changed |= preference != self.preference;
        self.preference = preference;
        self.serial = request.serial;
        if let Some(report) = request.report {
            self.note_report(now_us, report);
        }
    }

    fn note_report(&mut self, now: i64, report: Report) {
        // Store the report first so its `display_refresh_hz` bounds `fps_now_at(now)`.
        self.report = Some((now, report));
        let frame_interval = 1e6 / f64::from(self.fps_now_at(now).max(1));
        self.decode_busy_reports =
            if f64::from(report.decode_p90) * 100.0 > QUALITY_HOST_BUSY_ENCODE * frame_interval {
                self.decode_busy_reports + 1
            } else {
                0
            };
        let decoded = f64::from(report.frames_decoded);
        let presented = f64::from(report.frames_presented);
        self.present_busy_reports = if decoded > 0.0 && presented < QUALITY_PRESENTED_BUSY * decoded
        {
            self.present_busy_reports + 1
        } else {
            0
        };
        if decoded > 0.0 && presented >= QUALITY_PRESENTED_OK * decoded {
            self.present_ok_since.get_or_insert(now);
        } else {
            self.present_ok_since = None;
        }
    }

    /// The capture the owner applied. A capture without native or captured pixels is ignored.
    /// A new size whose display and viewport fit are unchanged is a SetQuality applied, however
    /// late; one with a new fit is the window's (or the display's) change.
    pub fn set_capture(&mut self, now: i64, capture: Capture) {
        if !capture.is_usable() {
            return;
        }
        let previous = self.capture.replace(capture);
        let Some(previous) = previous else {
            return;
        };
        if (previous.width, previous.height) == (capture.width, capture.height) {
            return;
        }
        // A new size's first key frame takes the switch rules, whoever changed it.
        self.switch = self.enabled;
        self.pending_size_at = None;
        let frame = |capture: &Capture| {
            (
                capture.native_width,
                capture.native_height,
                capture.fit_width,
                capture.fit_height,
            )
        };
        if frame(&previous) != frame(&capture) && self.enabled {
            let smaller = u64::from(capture.width) * u64::from(capture.height)
                < u64::from(previous.width) * u64::from(previous.height);
            let change = if smaller {
                Change::SizeDown
            } else {
                Change::SizeUp
            };
            self.record(now, change, Reason::Window);
        }
    }

    /// The Direct encoder's counts since it was made. A count below the last one is a new
    /// encoder's, and all of it is new. The first counts, and those that follow a gap in the
    /// reports (QUALITY_ENCODER_LOAD_GAP), add no activity.
    pub fn encoder_load(&mut self, now: i64, submitted: u64, replaced_pending: u64) {
        let (last_submitted, last_replaced) = self.encoder_raw;
        let grown = if submitted < last_submitted || replaced_pending < last_replaced {
            (submitted, replaced_pending)
        } else {
            (submitted - last_submitted, replaced_pending - last_replaced)
        };
        self.encoder_raw = (submitted, replaced_pending);
        let follows_reports = self
            .encoder_load_at
            .is_some_and(|at| now - at < QUALITY_ENCODER_LOAD_GAP);
        self.encoder_load_at = Some(now);
        if follows_reports {
            self.encoder_captured = self.encoder_captured.saturating_add(grown.0);
        }
        self.encoder_total = (
            self.encoder_total.0.saturating_add(grown.0),
            self.encoder_total.1.saturating_add(grown.1),
        );
        let (total_submitted, total_replaced) = self.encoder_total;
        self.encoder.push(
            now,
            total_submitted,
            total_replaced,
            QUALITY_HOST_BUSY_WINDOW,
        );
    }

    /// The bounds the transport takes now.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// The size reduction given and not applied yet, while the policy waits for it.
    pub fn reduction(&self) -> Option<Reduction> {
        let at = self.pending_size_at?;
        let from = self.pending_from?;
        Some(Reduction {
            from,
            until: at + QUALITY_SWITCH_WAIT,
        })
    }

    /// Whether a size change was given or applied since the last call: the attempt arms the
    /// switch rules for its key frame.
    pub fn take_switch(&mut self) -> bool {
        std::mem::take(&mut self.switch)
    }

    /// When the policy must be evaluated without a FEEDBACK.
    pub fn next_due(&self) -> Option<i64> {
        if !self.enabled || self.capture.is_none() {
            return None;
        }
        Some(
            self.last_eval
                .map_or(i64::MIN / 2, |at| at + QUALITY_EVALUATION_INTERVAL),
        )
    }

    pub fn stats(&self) -> QualityStats {
        QualityStats {
            manual: self.preference.manual,
            ..self.stats
        }
    }

    /// The next action in order; call until None after every evaluation.
    pub fn poll(&mut self) -> Option<HostAction> {
        self.actions.pop_front()
    }

    /// One evaluation, at every FEEDBACK evaluation and every QUALITY_EVALUATION_INTERVAL.
    pub fn evaluate(&mut self, inputs: &Inputs) {
        if !self.enabled {
            return;
        }
        let now = inputs.now_us;
        self.activity.push(
            now,
            inputs.changed_captures,
            self.encoder_captured,
            QUALITY_ACTIVITY_WINDOW,
        );
        if let (Some(live), Some(last)) = (inputs.live, self.last_eval) {
            if live.limited {
                self.stats.limited_ms += ((now - last).max(0) / MS) as u64;
            }
        }
        self.last_eval = Some(now);
        if let Some(live) = inputs.live {
            self.last_live = Some(live);
        }
        let signals = self.signals(now, inputs);
        self.condition = signals.condition(&self.preference);
        self.relayed = signals.relayed;
        if let (Some(live), Some(capture)) = (inputs.live, self.capture) {
            if self.preference.manual {
                self.manual_step(now, &live, &capture, &signals);
            } else {
                self.auto_step(now, &live, &capture, &signals);
            }
        }
        self.emit(now, &signals);
        if let Some(live) = inputs.live {
            self.sound_step(now, &live, &signals);
        }
        if let Some((change, reason)) = self.change_now.take() {
            self.record(now, change, reason);
        }
        self.send_state(now);
    }

    fn record(&mut self, now: i64, change: Change, reason: Reason) {
        self.last_change = (change, reason, now);
        self.stats.last_reason = reason.wire();
    }

    /// A step's change, unless another step of this evaluation already named one.
    fn note_change(&mut self, change: Change, reason: Reason) {
        self.change_now.get_or_insert((change, reason));
    }

    fn fresh_report(&self, now: i64) -> Option<Report> {
        self.report
            .filter(|(at, _)| now - at < QUALITY_REPORT_FRESH)
            .map(|(_, report)| report)
    }

    fn signals(&mut self, now: i64, inputs: &Inputs) -> Signals {
        let row = self.preference.row();
        let report = self.fresh_report(now);
        let live = inputs.live.unwrap_or_default();
        let has_live = inputs.live.is_some();
        let megapixels = self.capture.map_or(0.0, |capture| capture.megapixels());
        let fps_scale = fps_bps_scale(self.fps_now_at(now));
        let at_floor = f64::from(live.target_bps) <= f64::from(self.limits.bitrate_floor) * 1.01;
        let pressure = has_live
            && live.limited
            && (at_floor
                || f64::from(live.target_bps)
                    < f64::from(QUALITY_DOWN_BPS_PER_MP[row]) * fps_scale * megapixels);
        if pressure {
            self.bandwidth_since.get_or_insert(now);
        } else {
            self.bandwidth_since = None;
        }
        let below_congested = has_live
            && !self.preference.manual
            && live.limited
            && live.target_bps > 0
            && live.target_bps < QUALITY_CONGESTED_BELOW_BPS
            && live.carry_cap_bps < u64::from(QUALITY_CONGESTED_BELOW_BPS) * 2;
        if below_congested {
            self.congested_since.get_or_insert(now);
        } else {
            self.congested_since = None;
        }
        let held = self.bandwidth_since.map_or(0, |since| now - since);
        let backlog = live
            .decode_backlog_at_us
            .is_some_and(|at| now - at < QUALITY_DECODE_BACKLOG_WINDOW);
        let decoder_slow =
            backlog || (report.is_some() && self.decode_busy_reports >= QUALITY_BUSY_REPORTS);
        let presenter_slow = report.is_some() && self.present_busy_reports >= QUALITY_BUSY_REPORTS;
        let interval = 1e6 / f64::from(self.fps_now().max(1));
        // The encoder held captures up (the p90 counts only the encodes a capture waited behind), or its typical
        // encode is too slow for the rate whether or not anything waited.
        let limit = QUALITY_HOST_BUSY_ENCODE * interval;
        let encode_slow =
            live.capture_to_encoded_p90_us as f64 > limit || live.encode_p50_us as f64 > limit;
        // The opening of an encoder session (an attempt's first, and one for each new size) holds its first frame
        // back and the captures behind it replace each other: a window that holds little else reads that as an
        // encoder too slow for the rate. The encode times leave the opening out themselves
        // (`Attempt::measures_encoder`); the replaced captures are counted from the session's opening on, once a
        // whole window has passed since it.
        let opened = live.encoder_opened_us;
        let has_window = opened.is_some_and(|at| now - at >= QUALITY_HOST_BUSY_WINDOW);
        let (submitted, replaced) = self.encoder.growth_since(opened.unwrap_or(now));
        let replacing = has_window
            && submitted >= QUALITY_HOST_BUSY_MIN_CAPTURES
            && replaced as f64 > QUALITY_HOST_BUSY_REPLACED * submitted as f64;
        let host_busy =
            has_live && !live.limited && !live.constrained && (encode_slow || replacing);
        let fused_route = self.fused_tailscale_route(report, inputs.path_class);
        let relayed = fused_route == Some(TailscaleRoute::Relayed);
        let peer_relayed = fused_route == Some(TailscaleRoute::PeerRelay);
        // The captures that changed on the screen: the encoder's count of what capture handed it, which keeps those
        // the frame-rate cap or the closed admission gate held, since the frames the transport admitted are only what
        // a slow link carries. A Windows host that draws the pointer hands its encoder a picture for each move of it
        // (`desktop.cpp`, at most every 16 ms), so there pointer motion is change. A Mac's stream composites the
        // pointer only while the viewer does not draw its own (`video_session.m`); whether a move alone makes
        // ScreenCaptureKit deliver a frame is not measured.
        let (admitted, captured) = self.activity.growth();
        let per_second =
            admitted.max(captured) as f64 * SECOND as f64 / QUALITY_ACTIVITY_WINDOW as f64;
        Signals {
            decoder_slow,
            presenter_slow,
            host_busy,
            bandwidth_pressure: pressure,
            bandwidth_limited: held >= QUALITY_BANDWIDTH_HOLD,
            bandwidth_long: held >= QUALITY_LOSS_SIZE_OVERRIDE,
            relayed,
            peer_relayed,
            lossy: has_live && live.p_level >= QUALITY_LOSSY && !live.limited,
            high_jitter: has_live && live.jitter_us >= QUALITY_HIGH_JITTER,
            active: per_second >= f64::from(QUALITY_ACTIVE_CAPTURES[row]),
            p_level: live.p_level,
        }
    }

    fn fused_tailscale_route(
        &self,
        report: Option<Report>,
        path_class: u8,
    ) -> Option<TailscaleRoute> {
        let is_tailscale = path_class == crate::v2::PathClass::Tailscale.code();
        let dev = is_development_build();
        let viewer = if is_tailscale || dev {
            report.map(|report| report.tailscale_route)
        } else {
            None
        };
        let host = if is_tailscale || path_class == 0 || dev {
            self.host_tailscale_route
        } else {
            None
        };
        match (viewer, host) {
            (Some(TailscaleRoute::Relayed), _) | (_, Some(TailscaleRoute::Relayed)) => {
                Some(TailscaleRoute::Relayed)
            }
            (Some(TailscaleRoute::PeerRelay), _) | (_, Some(TailscaleRoute::PeerRelay)) => {
                Some(TailscaleRoute::PeerRelay)
            }
            (Some(TailscaleRoute::Direct), _) | (_, Some(TailscaleRoute::Direct)) => {
                Some(TailscaleRoute::Direct)
            }
            _ => None,
        }
    }

    // ---- ladders ------------------------------------------------------------------------------------------------

    /// True when auto has sustained severe bandwidth congestion (< 1.5 Mbps for QUALITY_BANDWIDTH_HOLD)
    /// or is currently operating on the congestion floor rung, unlocking the 640 px congestion floor
    /// below the 960 px healthy viewport floor.
    fn is_congested(&self) -> bool {
        if self.preference.manual {
            return false;
        }
        let held = self
            .congested_since
            .is_some_and(|since| self.last_eval.unwrap_or(since) - since >= QUALITY_BANDWIDTH_HOLD);
        let below_healthy = self.capture.is_some_and(|capture| {
            let native = u64::from(capture.native_long().max(1));
            let healthy_permille = (u64::from(capture.floor_long()) * 1000)
                .div_ceil(native)
                .min(1000) as u16;
            self.emitted.0 < healthy_permille
        });
        held || below_healthy
    }

    fn effective_floor_long(&self, capture: &Capture) -> u32 {
        if self.is_congested() {
            capture.congested_floor_long()
        } else {
            capture.floor_long()
        }
    }

    /// The long edges auto may choose, largest first: fractions of the fitted long edge, under
    /// the scale (and a constrained network's long edge), never below the healthy floor, rungs within
    /// QUALITY_RUNG_MERGE of the one above merged into it; under sustained severe congestion
    /// (< 1.5 Mbps) an extra congestion-floor rung (640 px) is appended at the bottom.
    fn size_ladder(&self, capture: &Capture) -> StackLadder<u32, SIZE_LADDER_CAP> {
        let healthy_floor = capture.floor_long();
        let native = capture.native_long();
        let fit = capture.fit_long();
        let scaled = (u64::from(native) * u64::from(self.preference.scale_permille) / 1000) as u32;
        let mut top = fit.min(scaled).max(healthy_floor);
        if self.preference.network_constrained {
            top = top.min(QUALITY_CONSTRAINED_LONG_EDGE).max(healthy_floor);
        }
        let mut ladder = StackLadder::from_one(top);
        for fraction in QUALITY_SIZE_RUNGS {
            let long = ((f64::from(fit) * fraction).round() as u32)
                .min(top)
                .max(healthy_floor);
            let last = *ladder.last().expect("the top");
            if f64::from(long) < f64::from(last) * (1.0 - QUALITY_RUNG_MERGE) {
                ladder.push(long);
            }
        }
        if self.is_congested() {
            let congested = capture.congested_floor_long();
            let last = *ladder.last().expect("the top");
            if f64::from(congested) < f64::from(last) * (1.0 - QUALITY_RUNG_MERGE) {
                ladder.push(congested);
            }
        }
        ladder
    }

    /// The frame-rate caps auto may choose, largest first: the bound (the capture rate,
    /// `max_fps`, the viewer's refresh, the priority's top rung, and in auto a relayed or
    /// metered path's cap and the display's), then the rungs below it.
    fn fps_ladder(&self) -> StackLadder<u8, FPS_LADDER_CAP> {
        self.fps_ladder_at(self.last_eval.unwrap_or(i64::MIN / 2))
    }

    fn fps_ladder_at(&self, now: i64) -> StackLadder<u8, FPS_LADDER_CAP> {
        let Some(capture) = self.capture else {
            return StackLadder::from_one(QUALITY_FPS_RUNGS[0]);
        };
        let mut bound = capture.rate().min(255) as u8;
        if self.preference.max_fps > 0 {
            bound = bound.min(self.preference.max_fps);
        }
        if let Some(refresh) = self
            .fresh_report(now)
            .map(|report| report.display_refresh_hz)
            .filter(|hz| *hz > 0)
        {
            bound = bound.min(refresh);
        }
        if !self.preference.manual {
            bound = bound.min(QUALITY_TOP_FPS[self.preference.row()]);
            if self.relayed {
                bound = bound.min(QUALITY_RELAYED_FPS);
            }
            if self.preference.network_expensive {
                bound = bound.min(QUALITY_EXPENSIVE_FPS);
            }
            if self.preference.network_constrained {
                bound = bound.min(QUALITY_CONSTRAINED_FPS);
            }
            if let Some(cap) = self.display_cap {
                bound = bound.min(cap);
            }
        } else if self.preference.priority >= 3 {
            bound = bound.min(QUALITY_TOP_FPS[self.preference.row()]);
        }
        let mut ladder = StackLadder::from_one(bound);
        for &rung in &QUALITY_FPS_RUNGS {
            if rung < bound {
                ladder.push(rung);
            }
        }
        ladder
    }

    /// The frame-rate cap in effect.
    fn fps_now(&self) -> u8 {
        self.fps_now_at(self.last_eval.unwrap_or(i64::MIN / 2))
    }

    fn fps_now_at(&self, now: i64) -> u8 {
        let ladder = self.fps_ladder_at(now);
        ladder[self.fps_rung.min(ladder.len() - 1)]
    }

    // ---- steps --------------------------------------------------------------------------------------------------

    fn auto_step(&mut self, now: i64, live: &Live, capture: &Capture, signals: &Signals) {
        let sizes = self.size_ladder(capture);
        self.size_rung = self.size_rung.min(sizes.len() - 1);
        if signals.bandwidth_pressure
            || signals.host_busy
            || signals.decoder_slow
            || signals.presenter_slow
        {
            self.last_bad = now;
        }
        self.display_step(now, signals);
        let fps = self.fps_ladder();
        self.fps_rung = self.fps_rung.min(fps.len() - 1);
        if now - self.last_revert >= QUALITY_DWELL_RESET {
            self.dwell = QUALITY_DWELL;
        }
        if self.revert(now, signals, sizes.len(), fps.len()) {
            return;
        }
        if self.step_down(now, live, capture, signals, &sizes, &fps) {
            return;
        }
        self.step_up(now, live, capture, signals, &sizes, &fps);
    }

    /// `viewer_busy` by presentation: steps the frame-rate cap down to the next rung below what is
    /// in effect (when the display's refresh is known), until the share presented has been good for
    /// QUALITY_PRESENTED_OK_HOLD or the reports stop (one older than QUALITY_REPORT_FRESH counts as
    /// absent). An unknown refresh gives no cap: frames a display did not time are not a rate it
    /// cannot show. Lifting the cap returns to the frame rate in force before it, or to a lower one
    /// bandwidth chose under it.
    fn display_step(&mut self, now: i64, signals: &Signals) {
        if signals.presenter_slow {
            let current = self.fps_now();
            let refresh = self
                .fresh_report(now)
                .map_or(0, |report| report.display_refresh_hz);
            // `fps_ladder` already clamps `current <= refresh` when `refresh > 0`, so the next lower
            // rung on `QUALITY_FPS_RUNGS` is always at or below `refresh` and strictly below `current`.
            let at_refresh = (refresh > 0)
                .then(|| {
                    QUALITY_FPS_RUNGS
                        .iter()
                        .copied()
                        .find(|&rung| rung < current)
                })
                .flatten();
            if let Some(cap) = at_refresh {
                // Keep the pre-cap rate across consecutive step-downs so lifting returns to it.
                if self.display_cap.is_none() {
                    self.fps_before_display_cap = current;
                }
                self.display_cap = Some(cap);
                self.present_busy_reports = 0;
                // The cap is the top of the capped ladder, and what is in force now.
                self.fps_rung = 0;
                self.stats.fps_changes += 1;
                self.note_change(Change::FpsDown, Reason::DisplayRate);
            }
            return;
        }
        let is_good = self
            .present_ok_since
            .is_some_and(|since| now - since >= QUALITY_PRESENTED_OK_HOLD);
        let is_absent = self.fresh_report(now).is_none();
        if self.display_cap.is_some() && (is_good || is_absent) {
            let keep = if self.fps_rung == 0 {
                self.fps_before_display_cap
            } else {
                self.fps_now()
            };
            self.display_cap = None;
            let ladder = self.fps_ladder();
            self.fps_rung = ladder
                .iter()
                .position(|rung| *rung <= keep)
                .unwrap_or(ladder.len() - 1);
            self.stats.fps_changes += 1;
            self.note_change(Change::FpsUp, Reason::Recovered);
        }
    }

    /// A step-up whose step-down's condition came back within QUALITY_REVERT_WINDOW is undone,
    /// and the dwell doubles.
    fn revert(&mut self, now: i64, signals: &Signals, sizes: usize, fps: usize) -> bool {
        let Some(probe) = self.probe else {
            return false;
        };
        if now - probe.at > QUALITY_REVERT_WINDOW {
            self.probe = None;
            return false;
        }
        if !signals.holds(probe.cause) {
            return false;
        }
        self.probe = None;
        let lowered = match probe.actuator {
            Actuator::Size if self.size_rung + 1 < sizes => self.lower(now, Actuator::Size, 1),
            Actuator::Fps if self.fps_rung + 1 < fps => self.lower(now, Actuator::Fps, 1),
            _ => false,
        };
        if lowered {
            self.down_causes.push(probe.cause);
            self.dwell = (self.dwell * 2).min(QUALITY_DWELL_MAX);
            self.last_revert = now;
            self.stats.reverts += 1;
            let change = match probe.actuator {
                Actuator::Size => Change::SizeDown,
                Actuator::Fps => Change::FpsDown,
            };
            self.note_change(change, Reason::ProbeFailed);
        }
        lowered
    }

    fn lower(&mut self, now: i64, actuator: Actuator, steps: usize) -> bool {
        match actuator {
            Actuator::Size => {
                self.size_rung += steps;
                self.stats.size_downs += 1;
                self.note_size_change(now);
            }
            Actuator::Fps => {
                self.fps_rung += steps;
                self.stats.fps_changes += 1;
            }
        }
        self.last_step_down = now;
        self.last_auto_change = now;
        true
    }

    fn note_size_change(&mut self, now: i64) {
        self.size_changes.push_back(now);
        while self
            .size_changes
            .front()
            .is_some_and(|at| now - at >= QUALITY_SIZE_CHANGE_WINDOW)
        {
            self.size_changes.pop_front();
        }
    }

    /// Whether `changes` more auto size changes fit in the window: QUALITY_MAX_SIZE_CHANGES_PER_MIN
    /// in any QUALITY_SIZE_CHANGE_WINDOW.
    fn size_changes_left(&self, now: i64, changes: usize) -> bool {
        let recent = self
            .size_changes
            .iter()
            .filter(|at| now - **at < QUALITY_SIZE_CHANGE_WINDOW)
            .count();
        recent + changes <= QUALITY_MAX_SIZE_CHANGES_PER_MIN as usize
    }

    /// Size waits while p_level is high, unless bandwidth has held the picture back long.
    fn size_waits_for_loss(signals: &Signals) -> bool {
        signals.p_level >= QUALITY_LOSS_SIZE_WAIT && !signals.bandwidth_long
    }

    fn step_down(
        &mut self,
        now: i64,
        live: &Live,
        capture: &Capture,
        signals: &Signals,
        sizes: &[u32],
        fps: &[u8],
    ) -> bool {
        if now - self.last_step_down < QUALITY_STEP_DOWN_SPACING {
            return false;
        }
        let (cause, reason) = if signals.decoder_slow {
            (Condition::ViewerBusy, Reason::DecoderSlow)
        } else if signals.host_busy {
            (Condition::HostBusy, Reason::EncoderSlow)
        } else if signals.bandwidth_limited {
            (Condition::BandwidthLimited, Reason::Bandwidth)
        } else {
            return false;
        };
        let size_floor = self.size_rung + 1 >= sizes.len();
        let fps_floor = self.fps_rung + 1 >= fps.len();
        let size_may =
            self.size_changes_left(now, 1) && !Self::size_waits_for_loss(signals) && !size_floor;
        let quiet_floor = QUALITY_QUIET_FPS_FLOOR[self.preference.row()];
        let current_fps = fps[self.fps_rung];
        let next_fps = fps.get(self.fps_rung + 1).copied();
        // Below 6 Mbps (or on a constrained link), interleave a 60 -> 30 fps step after the first
        // size step rather than shrinking resolution all the way to the floor at 60 fps (priority 0
        // keeps shedding size first as requested).
        let interleave_fps = cause == Condition::BandwidthLimited
            && self.preference.priority >= 1
            && (live.target_bps < QUALITY_INTERLEAVE_FPS_BELOW_BPS
                || self.preference.network_constrained)
            && current_fps > 30
            && next_fps.is_some_and(|rung| rung >= 30);
        let actuator = match cause {
            Condition::ViewerBusy => size_may.then_some(Actuator::Size),
            Condition::BandwidthLimited if interleave_fps && self.size_rung >= 1 => {
                Some(Actuator::Fps)
            }
            _ if !size_floor && (cause == Condition::HostBusy || signals.active) => {
                size_may.then_some(Actuator::Size)
            }
            Condition::BandwidthLimited
                if !signals.active && next_fps.is_some_and(|rung| rung >= quiet_floor) =>
            {
                Some(Actuator::Fps)
            }
            _ if !size_floor => size_may.then_some(Actuator::Size),
            _ => (!fps_floor).then_some(Actuator::Fps),
        };
        let Some(actuator) = actuator else {
            return false;
        };
        // On a bandwidth size step-down, jump directly to the highest lower rung whose FPS-scaled down
        // threshold fits the available rate (one reconfigure / keyframe instead of cascading), unless
        // an interleaved 60 -> 30 fps step is pending after the first size rung; HostBusy and
        // ViewerBusy keep stepping by 1 rung.
        let steps = if cause == Condition::BandwidthLimited
            && actuator == Actuator::Size
            && !interleave_fps
        {
            let rate = f64::from(live.target_bps).min(live.carry_cap_bps as f64);
            let down = f64::from(QUALITY_DOWN_BPS_PER_MP[self.preference.row()])
                * fps_bps_scale(current_fps);
            let target_rung = ((self.size_rung + 1)..sizes.len())
                .find(|&r| down * capture.megapixels_at(sizes[r]) <= rate)
                .unwrap_or(sizes.len() - 1);
            target_rung - self.size_rung
        } else {
            1
        };
        self.lower(now, actuator, steps);
        // A size step-down undoes a size step-up still on probation itself: the probe ends, so its
        // revert cannot add a change the size-change limit has no room for.
        if actuator == Actuator::Size
            && self
                .probe
                .is_some_and(|probe| probe.actuator == Actuator::Size)
        {
            self.probe = None;
        }
        for _ in 0..steps {
            self.down_causes.push(cause);
        }
        let change = match actuator {
            Actuator::Size => Change::SizeDown,
            Actuator::Fps => Change::FpsDown,
        };
        self.note_change(change, reason);
        true
    }

    /// One rung up after the dwell, when the carry cap carries the next rung at the up
    /// threshold. On an active screen the frame rate comes back first, on a quiet one the size.
    fn step_up(
        &mut self,
        now: i64,
        live: &Live,
        capture: &Capture,
        signals: &Signals,
        sizes: &[u32],
        fps: &[u8],
    ) {
        if self.probe.is_some() || signals.high_jitter {
            return;
        }
        let dwell = if signals.relayed {
            self.dwell * 2
        } else {
            self.dwell
        };
        if now - self.last_bad.max(self.last_auto_change) < dwell {
            return;
        }
        // On an active screen, bring frame rate back up to smooth 60 fps first, then restore
        // full resolution before chasing > 60 fps (e.g. 60 -> 120 fps). On a quiet screen,
        // restore full resolution first.
        let order = if signals.active && fps[self.fps_rung] < 60 {
            [Actuator::Fps, Actuator::Size]
        } else {
            [Actuator::Size, Actuator::Fps]
        };
        let below_top = |actuator: &Actuator| match actuator {
            Actuator::Size => self.size_rung > 0,
            Actuator::Fps => self.fps_rung > 0,
        };
        let Some(actuator) = order.iter().copied().find(below_top) else {
            return;
        };
        let up = f64::from(QUALITY_UP_BPS_PER_MP[self.preference.row()]);
        let carry = live.carry_cap_bps as f64;
        let allowed = match actuator {
            // The step and the revert it may need at once both fit in the limit.
            Actuator::Size => {
                let next = capture.megapixels_at(sizes[self.size_rung - 1]);
                let scale = fps_bps_scale(fps[self.fps_rung]);
                carry >= up * scale * next
                    && self.size_changes_left(now, 2)
                    && !Self::size_waits_for_loss(signals)
            }
            Actuator::Fps => {
                let next_fps = fps[self.fps_rung - 1];
                carry >= up * fps_bps_scale(next_fps) * capture.megapixels()
            }
        };
        if !allowed {
            return;
        }
        let change = match actuator {
            Actuator::Size => {
                self.size_rung -= 1;
                self.stats.size_ups += 1;
                self.note_size_change(now);
                Change::SizeUp
            }
            Actuator::Fps => {
                self.fps_rung -= 1;
                self.stats.fps_changes += 1;
                Change::FpsUp
            }
        };
        self.last_auto_change = now;
        self.probe = Some(Probe {
            at: now,
            actuator,
            cause: self
                .down_causes
                .pop()
                .unwrap_or(Condition::BandwidthLimited),
        });
        self.note_change(change, Reason::Recovered);
    }

    /// Manual keeps the person's size. At priority 3 and 4 a constrained path halves the
    /// frame-rate cap down to the lowest rung before the constrained quantiser cap applies;
    /// the cap comes back after the dwell without one.
    fn manual_step(&mut self, now: i64, live: &Live, _capture: &Capture, _signals: &Signals) {
        if self.preference.priority < 3 {
            self.fps_rung = 0;
            return;
        }
        let fps_len = self.fps_ladder().len();
        self.fps_rung = self.fps_rung.min(fps_len - 1);
        if live.constrained {
            self.last_constrained = now;
            if self.fps_rung + 1 < fps_len && now - self.last_step_down >= QUALITY_STEP_DOWN_SPACING
            {
                self.fps_rung += 1;
                self.last_step_down = now;
                self.last_auto_change = now;
                self.stats.fps_changes += 1;
                self.note_change(Change::FpsDown, Reason::Bandwidth);
            }
        } else if self.fps_rung > 0
            && now - self.last_constrained.max(self.last_auto_change) >= self.dwell
        {
            self.fps_rung -= 1;
            self.last_auto_change = now;
            self.stats.fps_changes += 1;
            self.note_change(Change::FpsUp, Reason::Recovered);
        }
    }

    // ---- outputs ------------------------------------------------------------------------------------------------

    fn compute_limits(&self, signals: &Signals, fps_len: usize) -> Limits {
        if !self.enabled {
            return Limits::STEP1;
        }
        let row = self.preference.row();
        let auto = !self.preference.manual;
        let asked = (self.preference.max_bitrate_kbps > 0)
            .then(|| self.preference.max_bitrate_kbps.saturating_mul(1000));
        let mut cap = asked;
        let lower = |cap: Option<u32>, limit: u32| Some(cap.map_or(limit, |cap| cap.min(limit)));
        if auto && signals.relayed {
            cap = lower(cap, QUALITY_RELAYED_CEILING);
        }
        if auto && self.preference.network_expensive {
            cap = lower(cap, QUALITY_EXPENSIVE_CEILING);
        }
        if auto && self.preference.network_constrained {
            cap = lower(cap, QUALITY_CONSTRAINED_CEILING);
        }
        let (max_qp, max_qp_constrained) = QUALITY_MAX_QP[row];
        let halving =
            self.preference.manual && self.preference.priority >= 3 && self.fps_rung + 1 < fps_len;
        Limits {
            bitrate_floor: QUALITY_BITRATE_FLOOR,
            pace_min: QUALITY_PACE_MIN,
            ceiling_factor: QUALITY_CEILING_FACTOR[row],
            ceiling_cap: cap,
            ceiling_raise: asked,
            start_bps: if auto && signals.relayed {
                QUALITY_RELAYED_START
            } else if auto && signals.peer_relayed {
                QUALITY_PEER_RELAY_START
            } else {
                BITRATE_START
            },
            max_qp,
            max_qp_constrained,
            constrained_cap: !halving,
            fec_floor: QUALITY_FEC_FLOOR[row],
            switch_key_fec: QUALITY_SWITCH_KEY_FEC,
        }
    }

    /// SetQuality when the size or the frame-rate cap changed, and the transport's bounds.
    fn emit(&mut self, now: i64, signals: &Signals) {
        let fps = self.fps_ladder();
        self.fps_rung = self.fps_rung.min(fps.len() - 1);
        let limits = self.compute_limits(signals, fps.len());
        let reason = self.context_reason(signals);
        self.note_limits(&limits, reason);
        self.limits = limits;
        let Some(capture) = self.capture else {
            // The request is the reason of the size it gives once a capture comes.
            return;
        };
        self.request_changed = false;
        if self
            .pending_size_at
            .is_some_and(|at| now - at >= QUALITY_SWITCH_WAIT)
        {
            self.pending_size_at = None;
        }
        let permille = self.size_permille(&capture);
        let cap = fps[self.fps_rung];
        let max_fps = if u32::from(cap) >= capture.rate() {
            0
        } else {
            cap
        };
        let (last_permille, last_fps) = self.emitted;
        if (permille, max_fps) == (last_permille, last_fps) {
            return;
        }
        let rate = capture.rate().min(255) as u8;
        let effective = |fps: u8| if fps == 0 { rate } else { fps };
        if permille != last_permille {
            self.switch = true;
            self.pending_size_at = Some(now);
            self.pending_from =
                (permille < last_permille).then_some((capture.width, capture.height));
            let change = if permille < last_permille {
                Change::SizeDown
            } else {
                Change::SizeUp
            };
            self.note_change(change, reason.unwrap_or(Reason::Window));
        } else {
            let change = if effective(max_fps) < effective(last_fps) {
                Change::FpsDown
            } else {
                Change::FpsUp
            };
            self.note_change(change, reason.unwrap_or(Reason::Recovered));
        }
        self.emitted = (permille, max_fps);
        self.actions.push_back(HostAction::SetQuality {
            long_edge_permille: permille,
            max_fps,
        });
    }

    /// A ceiling or quantiser change the steps did not name: the request's, a relayed or
    /// metered path's, or the end of one.
    fn note_limits(&mut self, limits: &Limits, reason: Option<Reason>) {
        let path = self
            .last_live
            .map_or(BITRATE_CEILING_MAX_LAN, |live| live.path_ceiling_bps);
        let (before, after) = (self.limits.ceiling_on(path), limits.ceiling_on(path));
        let reason = reason.unwrap_or(Reason::Recovered);
        if after != before {
            let change = if after < before {
                Change::CeilingDown
            } else {
                Change::CeilingUp
            };
            self.note_change(change, reason);
        } else if limits.max_qp != self.limits.max_qp {
            let change = if limits.max_qp < self.limits.max_qp {
                Change::Sharper
            } else {
                Change::Softer
            };
            self.note_change(change, reason);
        }
    }

    /// Why an output changed that no step changed: the request, a relayed or metered path; None
    /// for none of them.
    fn context_reason(&self, signals: &Signals) -> Option<Reason> {
        if self.request_changed {
            Some(Reason::Requested)
        } else if signals.relayed {
            Some(Reason::Relay)
        } else if self.preference.network_expensive || self.preference.network_constrained {
            Some(Reason::Metered)
        } else {
            None
        }
    }

    /// In permille of the native long edge: the scale at the top rung and in manual, a rung's
    /// long edge below it; never above the scale or below the floor.
    fn size_permille(&self, capture: &Capture) -> u16 {
        let native = u64::from(capture.native_long().max(1));
        let permille_of = |long: u32| (u64::from(long) * 1000).div_ceil(native).min(1000) as u16;
        let healthy_floor = permille_of(capture.floor_long());
        let scale = self.preference.scale_permille;
        if self.preference.manual {
            return scale.max(healthy_floor);
        }
        let floor = permille_of(self.effective_floor_long(capture));
        let sizes = self.size_ladder(capture);
        let rung = self.size_rung.min(sizes.len() - 1);
        if rung == 0 && !self.preference.network_constrained {
            return scale.max(healthy_floor);
        }
        permille_of(sizes[rung])
            .min(scale.max(healthy_floor))
            .max(floor)
    }

    /// Whether neither size nor frame rate can go lower.
    fn at_lowest_rungs(&self) -> bool {
        let fps_lowest = self.fps_rung + 1 >= self.fps_ladder().len();
        if self.preference.manual {
            return self.preference.priority < 3 || fps_lowest;
        }
        let size_lowest = self
            .capture
            .is_none_or(|capture| self.size_rung + 1 >= self.size_ladder(&capture).len());
        size_lowest && fps_lowest
    }

    /// The sound point ("Sound on a poor connection"): one point at a time, lowered only while
    /// bandwidth holds the picture back or the network is constrained, and only with the
    /// person's leave and the host sharing sound.
    fn sound_step(&mut self, now: i64, live: &Live, signals: &Signals) {
        let point = if !self.audio_shared || !self.preference.sound_may_reduce {
            self.reduce_since = None;
            self.pause_since = None;
            self.restore_since = None;
            SoundPoint::Full
        } else {
            self.next_sound(now, live, signals)
        };
        if point != self.sound {
            self.sound = point;
            if self.audio_shared {
                self.actions.push_back(HostAction::SetAudioPoint(point));
            }
        }
    }

    fn next_sound(&mut self, now: i64, live: &Live, signals: &Signals) -> SoundPoint {
        let poor = signals.bandwidth_limited || self.preference.network_constrained;
        let held = |since: &mut Option<i64>, holds: bool, hold: i64| {
            if !holds {
                *since = None;
                return false;
            }
            now - *since.get_or_insert(now) >= hold
        };
        match self.sound {
            SoundPoint::Full => {
                let below = if live.p_level >= QUALITY_LOSSY {
                    QUALITY_AUDIO_REDUCE_BELOW_LOSSY
                } else {
                    QUALITY_AUDIO_REDUCE_BELOW
                };
                let is_low = poor && live.target_bps < below;
                if held(&mut self.reduce_since, is_low, QUALITY_AUDIO_REDUCE_HOLD) {
                    self.reduce_since = None;
                    return SoundPoint::Reduced;
                }
                SoundPoint::Full
            }
            SoundPoint::Reduced => {
                let is_high = live.target_bps >= QUALITY_AUDIO_RESTORE_ABOVE;
                if held(&mut self.restore_since, is_high, QUALITY_AUDIO_RESTORE_HOLD) {
                    self.restore_since = None;
                    self.pause_since = None;
                    return SoundPoint::Full;
                }
                let floor = f64::from(self.limits.bitrate_floor) * 1.01;
                let is_bottom =
                    poor && f64::from(live.target_bps) <= floor && self.at_lowest_rungs();
                if held(&mut self.pause_since, is_bottom, QUALITY_AUDIO_PAUSE_HOLD) {
                    self.pause_since = None;
                    return SoundPoint::Paused;
                }
                SoundPoint::Reduced
            }
            SoundPoint::Paused => {
                let floor = f64::from(self.limits.bitrate_floor) * 1.01;
                let is_recovered = !signals.bandwidth_limited && f64::from(live.target_bps) > floor;
                if !self.at_lowest_rungs()
                    || held(
                        &mut self.restore_since,
                        is_recovered,
                        QUALITY_AUDIO_RESTORE_HOLD,
                    )
                {
                    self.restore_since = None;
                    return SoundPoint::Reduced;
                }
                SoundPoint::Paused
            }
        }
    }

    /// The state in force; None until the capture is known.
    fn state(&self, now: i64) -> Option<State> {
        let capture = self.capture?;
        let live = self.last_live.unwrap_or_default();
        let saturate = |value: u32| u16::try_from(value).unwrap_or(u16::MAX);
        let rate = capture.rate().min(255) as u8;
        let (_, max_fps) = self.emitted;
        // The most the newest attempt's path carries; before any, the most a path carries (LAN's),
        // so a request is called clamped above only when no path could carry it.
        let path = if live.path_ceiling_bps > 0 {
            live.path_ceiling_bps
        } else {
            BITRATE_CEILING_MAX_LAN
        };
        let max_bitrate = self.preference.max_bitrate_kbps.saturating_mul(1000);
        let scaled_long =
            u64::from(capture.native_long()) * u64::from(self.preference.scale_permille) / 1000;
        let (change, reason, at) = self.last_change;
        let age = if at <= i64::MIN / 4 {
            u32::MAX
        } else {
            u32::try_from((now - at).max(0) / MS).unwrap_or(u32::MAX)
        };
        Some(State {
            manual: self.preference.manual,
            size_clamped: scaled_long < u64::from(capture.floor_long()),
            fps_clamped: u32::from(self.preference.max_fps) > capture.rate(),
            bitrate_clamped: max_bitrate > 0
                && (max_bitrate > path || max_bitrate < self.limits.bitrate_floor),
            size_change_pending: self.pending_size_at.is_some(),
            sound: self.audio_shared.then_some(self.sound),
            serial: self.serial,
            native_width: saturate(capture.native_width),
            native_height: saturate(capture.native_height),
            capture_width: saturate(capture.width),
            capture_height: saturate(capture.height),
            fps_cap: if max_fps == 0 { rate } else { max_fps },
            max_qp: if live.max_qp > 0 {
                live.max_qp
            } else {
                self.limits.max_qp
            },
            target_bitrate_kbps: live.target_bps / 1000,
            // Before an attempt validated, the ceiling the bounds give on the path assumed below.
            ceiling_kbps: if live.ceiling_bps > 0 {
                live.ceiling_bps
            } else {
                self.limits.ceiling_on(path)
            } / 1000,
            fec_percent: (live.fec_ratio * 100.0).round().clamp(0.0, 255.0) as u8,
            condition: self.condition,
            last_change: change,
            last_reason: reason,
            last_change_age_ms: age,
            floor_long_edge: saturate(capture.floor_long()),
            fps_bound: rate,
            live_size: true,
            live_max_qp: true,
            live_fps: true,
        })
    }

    /// QUALITY_STATE on any change but the age (the target once it moved 10 %), at most every
    /// QUALITY_STATE_MIN_SPACING and at least every QUALITY_STATE_MAX_SPACING.
    fn send_state(&mut self, now: i64) {
        let Some(state) = self.state(now) else {
            return;
        };
        let due = match &self.sent {
            None => true,
            Some((at, sent)) => {
                let elapsed = now - at;
                elapsed >= QUALITY_STATE_MAX_SPACING
                    || (elapsed >= QUALITY_STATE_MIN_SPACING && Self::differs(sent, &state))
            }
        };
        if due {
            self.sent = Some((now, state));
            self.actions.push_back(HostAction::QualityState(state));
        }
    }

    fn differs(sent: &State, state: &State) -> bool {
        let moved = (f64::from(state.target_bitrate_kbps) - f64::from(sent.target_bitrate_kbps))
            .abs()
            >= QUALITY_STATE_TARGET_STEP * f64::from(sent.target_bitrate_kbps);
        let same = State {
            last_change_age_ms: sent.last_change_age_ms,
            target_bitrate_kbps: sent.target_bitrate_kbps,
            ..*state
        };
        moved || same != *sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: i64 = 100 * MS;

    fn request(priority: u8, sound_may_reduce: bool) -> Request {
        Request {
            manual: false,
            network_expensive: false,
            network_constrained: false,
            sound_may_reduce,
            serial: 1,
            scale_permille: 1000,
            priority,
            max_fps: 0,
            max_bitrate_kbps: 0,
            report: None,
        }
    }

    /// The policy, with an owner that applies every SetQuality to a 2560x1600 display, at once
    /// unless `apply_after` says how much later.
    struct Owner {
        policy: QualityPolicy,
        request: Request,
        now: i64,
        capture: Capture,
        apply_after: i64,
        to_apply: VecDeque<(i64, u16)>,
        actions: Vec<(i64, HostAction)>,
        /// The validated path's class (`v2::PathClass`), 0 for none.
        path_class: u8,
    }

    impl Owner {
        fn new(request: Request, audio: bool) -> Self {
            let mut policy = QualityPolicy::default();
            policy.enable();
            policy.set_audio(audio);
            let now = SECOND;
            policy.request(request, now);
            let capture = Capture {
                native_width: 2560,
                native_height: 1600,
                fit_width: 2560,
                fit_height: 1600,
                width: 2560,
                height: 1600,
                rate_hz: 120,
            };
            policy.set_capture(now, capture);
            Self {
                policy,
                request,
                now,
                capture,
                apply_after: 0,
                to_apply: VecDeque::new(),
                actions: Vec::new(),
                path_class: 0,
            }
        }

        /// The request again, carrying `report`.
        fn report(&mut self, report: Report) {
            let request = Request {
                report: Some(report),
                ..self.request
            };
            self.policy.request(request, self.now);
        }

        fn run(&mut self, duration: i64, live: impl Fn(&Capture) -> Live) {
            let until = self.now + duration;
            while self.now < until {
                self.apply_due();
                let inputs = Inputs {
                    now_us: self.now,
                    changed_captures: 0,
                    path_class: self.path_class,
                    live: Some(live(&self.capture)),
                };
                self.policy.evaluate(&inputs);
                while let Some(action) = self.policy.poll() {
                    if let HostAction::SetQuality {
                        long_edge_permille, ..
                    } = action
                    {
                        self.to_apply
                            .push_back((self.now + self.apply_after, long_edge_permille));
                        self.apply_due();
                    }
                    self.actions.push((self.now, action));
                }
                self.now += STEP;
            }
        }

        fn apply_due(&mut self) {
            while self.to_apply.front().is_some_and(|(at, _)| *at <= self.now) {
                let (_, long_edge_permille) = self.to_apply.pop_front().expect("a due capture");
                let long = (2560 * u32::from(long_edge_permille) / 1000)
                    .max(QUALITY_CONGESTED_FLOOR_LONG_EDGE);
                self.capture.width = long / 2 * 2;
                self.capture.height = long * 1600 / 2560 / 2 * 2;
                self.policy.set_capture(self.now, self.capture);
            }
        }

        /// The SetQuality actions that changed the size: (time, long_edge_permille).
        fn size_changes(&self) -> Vec<(i64, u16)> {
            let mut last = 1000;
            self.sizes()
                .into_iter()
                .filter_map(|(at, permille, _)| {
                    let changed = permille != last;
                    last = permille;
                    changed.then_some((at, permille))
                })
                .collect()
        }

        /// The cap of the newest SetQuality, the capture rate's 120 for none.
        fn fps_cap(&self) -> u8 {
            match self.sizes().last().map(|(_, _, max_fps)| *max_fps) {
                None | Some(0) => 120,
                Some(cap) => cap,
            }
        }
    }

    /// The most size changes in any QUALITY_SIZE_CHANGE_WINDOW.
    fn most_in_a_window(changes: &[(i64, u16)]) -> usize {
        (0..changes.len())
            .map(|index| {
                let start = changes[index].0;
                changes[index..]
                    .iter()
                    .take_while(|(at, _)| *at < start + QUALITY_SIZE_CHANGE_WINDOW)
                    .count()
            })
            .max()
            .unwrap_or(0)
    }

    /// A viewer's report: `presented` of 60 decoded frames, refresh unknown.
    fn presenting(presented: u16) -> Report {
        Report {
            display_refresh_hz: 0,
            tailscale_route: TailscaleRoute::Unknown,
            decode_p90: 0,
            present_p90: 0,
            frames_decoded: 60,
            frames_presented: presented,
            interval_ms: 250,
        }
    }

    /// A path that neither holds the picture back nor carries a step up.
    fn steady(_: &Capture) -> Live {
        Live {
            target_bps: 10_000_000,
            carry_cap_bps: 1_000_000,
            ..Live::default()
        }
    }

    impl Owner {
        fn points(&self) -> Vec<(i64, SoundPoint)> {
            self.actions
                .iter()
                .filter_map(|(at, action)| match action {
                    HostAction::SetAudioPoint(point) => Some((*at, *point)),
                    _ => None,
                })
                .collect()
        }

        fn sizes(&self) -> Vec<(i64, u16, u8)> {
            self.actions
                .iter()
                .filter_map(|(at, action)| match action {
                    HostAction::SetQuality {
                        long_edge_permille,
                        max_fps,
                    } => Some((*at, *long_edge_permille, *max_fps)),
                    _ => None,
                })
                .collect()
        }

        fn states(&self) -> Vec<State> {
            self.actions
                .iter()
                .filter_map(|(_, action)| match action {
                    HostAction::QualityState(state) => Some(*state),
                    _ => None,
                })
                .collect()
        }
    }

    /// A path that holds the target at `target_bps` and lowers it (`limited`).
    fn poor(target_bps: u32, p_level: f64) -> impl Fn(&Capture) -> Live {
        move |_| Live {
            target_bps,
            limited: true,
            carry_cap_bps: u64::from(target_bps),
            p_level,
            ..Live::default()
        }
    }

    fn good(_: &Capture) -> Live {
        Live {
            target_bps: 10_000_000,
            carry_cap_bps: 100_000_000,
            ..Live::default()
        }
    }

    /// Sound point (§15): a falling target reduces, then pauses only once size and frame rate are at their
    /// lowest rungs; a rising one leaves paused at the first rung regained, and goes back to full only after
    /// 10 s at 6 Mbps. No point is skipped.
    #[test]
    fn the_sound_point_moves_one_point_at_a_time_and_pauses_only_at_the_bottom() {
        let mut owner = Owner::new(request(2, true), true);
        owner.run(40 * SECOND, poor(QUALITY_BITRATE_FLOOR, 0.0));
        let points = owner.points();
        let kinds: Vec<SoundPoint> = points.iter().map(|(_, point)| *point).collect();
        assert_eq!(kinds, [SoundPoint::Reduced, SoundPoint::Paused]);
        let (paused_at, _) = points[1];
        let lowest = *owner.sizes().last().expect("steps");
        assert_eq!(
            (lowest.1, lowest.2),
            (250, 15),
            "the lowest size (640 px congestion floor) and frame-rate rungs"
        );
        assert!(
            paused_at >= lowest.0 + QUALITY_AUDIO_PAUSE_HOLD,
            "paused at {paused_at}, the lowest rungs reached at {}",
            lowest.0
        );
        assert!(owner.states().iter().all(|state| state.sound.is_some()));
        owner.run(60 * SECOND, good);
        let points = owner.points();
        let kinds: Vec<SoundPoint> = points.iter().map(|(_, point)| *point).collect();
        assert_eq!(
            kinds,
            [
                SoundPoint::Reduced,
                SoundPoint::Paused,
                SoundPoint::Reduced,
                SoundPoint::Full
            ]
        );
        assert!(points[3].0 - points[2].0 >= QUALITY_AUDIO_RESTORE_HOLD);
    }

    /// Sound point (§15): loss alone lowers nothing, and while p_level is at least 1 % sound is reduced only
    /// below 3 Mbps.
    #[test]
    fn loss_alone_never_lowers_the_sound_point() {
        let mut owner = Owner::new(request(2, true), true);
        let lossy = |_: &Capture| Live {
            target_bps: 2_500_000,
            carry_cap_bps: 2_500_000,
            p_level: 0.05,
            ..Live::default()
        };
        owner.run(30 * SECOND, lossy);
        assert!(owner.points().is_empty(), "{:?}", owner.points());
        let mut owner = Owner::new(request(2, true), true);
        owner.run(30 * SECOND, poor(3_500_000, 0.05));
        assert!(owner.points().is_empty(), "{:?}", owner.points());
        owner.run(10 * SECOND, poor(1_800_000, 0.05));
        assert_eq!(
            owner.points().first().map(|(_, point)| *point),
            Some(SoundPoint::Reduced)
        );
    }

    /// Sound point (§15): nothing is lowered with the person's bit clear, or when the host shares no sound;
    /// a state then carries no point unless sound is shared.
    #[test]
    fn the_sound_point_stays_full_without_leave_or_shared_sound() {
        for (sound_may_reduce, audio) in [(false, true), (true, false)] {
            let mut owner = Owner::new(request(2, sound_may_reduce), audio);
            owner.run(40 * SECOND, poor(QUALITY_BITRATE_FLOOR, 0.0));
            assert!(owner.points().is_empty(), "{:?}", owner.points());
            let expected = audio.then_some(SoundPoint::Full);
            assert!(owner.states().iter().all(|state| state.sound == expected));
        }
    }

    /// Sound point (§15): the host's sharing going off and on again starts the point over at
    /// full, as the lane's owner does at every change, even with no step between the two:
    /// under a link that stays poor it is lowered again, one point at a time.
    #[test]
    fn a_change_of_shared_sound_starts_the_sound_point_over_at_full() {
        let mut owner = Owner::new(request(2, true), true);
        owner.run(40 * SECOND, poor(QUALITY_BITRATE_FLOOR, 0.0));
        assert_eq!(
            owner.points().last().map(|(_, point)| *point),
            Some(SoundPoint::Paused)
        );
        owner.policy.set_audio(false);
        owner.policy.set_audio(true);
        let before = owner.points().len();
        owner.run(40 * SECOND, poor(QUALITY_BITRATE_FLOOR, 0.0));
        let again: Vec<SoundPoint> = owner.points()[before..]
            .iter()
            .map(|(_, point)| *point)
            .collect();
        assert_eq!(again, [SoundPoint::Reduced, SoundPoint::Paused]);
    }

    /// Issue #814: in manual mode with `priority < 3` (where `at_lowest_rungs()` is unconditionally true),
    /// `SoundPoint::Paused` must still recover to `Reduced` and then `Full` once the link is no longer
    /// constrained and bitrate climbs.
    #[test]
    fn sound_leaves_paused_when_bitrate_recovers_even_in_manual_mode() {
        let mut req = request(2, true);
        req.manual = true;
        let mut owner = Owner::new(req, true);
        owner.run(20 * SECOND, poor(QUALITY_BITRATE_FLOOR, 0.0));
        let kinds: Vec<SoundPoint> = owner.points().iter().map(|(_, p)| *p).collect();
        assert_eq!(kinds, [SoundPoint::Reduced, SoundPoint::Paused]);
        owner.run(30 * SECOND, good);
        let kinds: Vec<SoundPoint> = owner.points().iter().map(|(_, p)| *p).collect();
        assert_eq!(
            kinds,
            [
                SoundPoint::Reduced,
                SoundPoint::Paused,
                SoundPoint::Reduced,
                SoundPoint::Full,
            ]
        );

        // M2: recovery out of `SoundPoint::Paused` must also succeed while `network_constrained`
        // remains true once bandwidth pressure lifts and target bitrate climbs above floor.
        let mut constrained = request(2, true);
        constrained.manual = true;
        constrained.network_constrained = true;
        let mut owner = Owner::new(constrained, true);
        owner.run(20 * SECOND, poor(QUALITY_BITRATE_FLOOR, 0.0));
        let kinds: Vec<SoundPoint> = owner.points().iter().map(|(_, p)| *p).collect();
        assert_eq!(kinds, [SoundPoint::Reduced, SoundPoint::Paused]);
        owner.run(30 * SECOND, good);
        let kinds: Vec<SoundPoint> = owner.points().iter().map(|(_, p)| *p).collect();
        assert_eq!(
            kinds,
            [
                SoundPoint::Reduced,
                SoundPoint::Paused,
                SoundPoint::Reduced,
                SoundPoint::Full,
            ]
        );
    }

    /// Steps the default 2560x1600 auto session down one size rung at a time through `rates`.
    fn descend_by_rung(owner: &mut Owner, rates: &[u32]) {
        for &rate in rates {
            let before = owner.size_changes().len();
            let start = owner.now;
            while owner.size_changes().len() == before {
                assert!(
                    owner.now < start + 15 * SECOND,
                    "{:?}",
                    owner.size_changes()
                );
                owner.run(STEP, poor(rate, 0.0));
            }
        }
    }

    /// Thrash: never more than 6 size changes in any 60 s, and a recovery that the limit holds back resumes as
    /// soon as the window has room again: a full descent's recovery reaches the fit, its deferred step-up
    /// coming when the descent's first change leaves the window.
    #[test]
    fn the_size_change_limit_defers_a_recovery_and_never_stops_it() {
        let mut owner = Owner::new(request(2, false), false);
        descend_by_rung(&mut owner, &[5_500_000, 4_000_000, 2_800_000, 2_000_000]);
        owner.run(80 * SECOND, good);
        let changes = owner.size_changes();
        assert!(
            changes.iter().any(|(_, permille)| *permille == 500),
            "{changes:?}"
        );
        assert!(
            most_in_a_window(&changes) <= QUALITY_MAX_SIZE_CHANGES_PER_MIN as usize,
            "{changes:?}"
        );
        let first = changes[0].0;
        assert!(
            changes
                .iter()
                .any(|(at, _)| (first + QUALITY_SIZE_CHANGE_WINDOW
                    ..first + QUALITY_SIZE_CHANGE_WINDOW + STEP)
                    .contains(at)),
            "{changes:?}"
        );
        assert_eq!(changes.last().map(|(_, permille)| *permille), Some(1000));
    }

    /// Back-off: a step-up whose cause comes back within 5 s is reverted, and the next waits a dwell twice the
    /// last, up to 80 s.
    #[test]
    fn a_reverted_step_up_doubles_the_dwell_up_to_eighty_seconds() {
        let mut owner = Owner::new(request(2, false), false);
        let only_lower = |capture: &Capture| {
            if capture.width == 2560 {
                poor(5_500_000, 0.0)(capture)
            } else {
                Live {
                    target_bps: 40_000_000,
                    carry_cap_bps: 60_000_000,
                    ..Live::default()
                }
            }
        };
        owner.run(260 * SECOND, only_lower);
        let ups: Vec<i64> = owner
            .sizes()
            .windows(2)
            .filter(|pair| pair[0].1 < 1000 && pair[1].1 == 1000)
            .map(|pair| pair[1].0)
            .collect();
        assert_eq!(ups.len(), 5, "{:?}", owner.sizes());
        let gaps: Vec<i64> = ups.windows(2).map(|pair| pair[1] - pair[0]).collect();
        for (gap, dwell) in gaps.iter().zip([20, 40, 80, 80]) {
            let dwell = dwell * SECOND;
            assert!((dwell..dwell + 5 * SECOND).contains(gap), "gaps {gaps:?}");
        }
        assert_eq!(owner.policy.stats().reverts, 5);
        assert_eq!(
            owner.states().last().map(|state| state.last_reason),
            Some(Reason::ProbeFailed)
        );
    }

    /// Thrash: a size step-up may be reverted at once, so it is taken only while the window has room for it and
    /// its revert. Five changes in the window (four down, one up) and then a step-up that fails stay within 6.
    #[test]
    fn a_size_step_up_leaves_room_for_its_revert_in_the_size_change_limit() {
        let mut owner = Owner::new(request(2, false), false);
        descend_by_rung(&mut owner, &[5_500_000, 4_000_000, 2_800_000, 2_000_000]);
        let fails_above_600 = |capture: &Capture| {
            if capture.width > 1536 {
                poor(2_000_000, 0.0)(capture)
            } else {
                Live {
                    target_bps: 40_000_000,
                    carry_cap_bps: 60_000_000,
                    ..Live::default()
                }
            }
        };
        owner.run(70 * SECOND, fails_above_600);
        let changes = owner.size_changes();
        assert!(owner.policy.stats().reverts >= 1, "{changes:?}");
        assert_eq!(
            most_in_a_window(&changes),
            QUALITY_MAX_SIZE_CHANGES_PER_MIN as usize,
            "the limit is reached and never passed: {changes:?}"
        );
    }

    /// Thrash: a step-down for another cause while a size step-up is still on probation takes the size back
    /// down itself, so the probe ends there and its own cause coming back reverts nothing. Three steps down to
    /// 600 and two up to 850 (the fifth change), a decoder step-down to 700 at the sixth, then bandwidth again:
    /// within 6.
    #[test]
    fn a_step_down_during_a_size_probe_ends_the_probe() {
        let mut owner = Owner::new(request(2, false), false);
        descend_by_rung(&mut owner, &[5_500_000, 4_000_000, 2_800_000]);
        while owner.size_changes().len() < 5 {
            assert!(owner.now < 60 * SECOND, "{:?}", owner.size_changes());
            owner.run(STEP, good);
        }
        let stepped_up = owner.now;
        while owner.size_changes().len() < 6 {
            assert!(
                owner.now < stepped_up + 2 * SECOND,
                "{:?}",
                owner.size_changes()
            );
            owner.report(Report {
                // At 30 fps the frame interval is 33.3 ms, so 0.75 * interval is 25 ms (250 × 100 µs).
                decode_p90: 260,
                ..presenting(60)
            });
            owner.run(250 * MS, good);
        }
        owner.run(4 * SECOND, poor(3_000_000, 0.0));
        let changes = owner.size_changes();
        let permilles: Vec<u16> = changes.iter().map(|(_, permille)| *permille).collect();
        assert_eq!(
            permilles[..6],
            [850, 700, 600, 700, 850, 700],
            "{changes:?}"
        );
        assert!(
            most_in_a_window(&changes) <= QUALITY_MAX_SIZE_CHANGES_PER_MIN as usize,
            "{changes:?}"
        );
    }

    /// Runs `duration` with `report` every 250 ms.
    fn run_reporting(
        owner: &mut Owner,
        duration: i64,
        report: Report,
        live: impl Fn(&Capture) -> Live + Copy,
    ) {
        let until = owner.now + duration;
        while owner.now < until {
            owner.report(report);
            owner.run(250 * MS, live);
        }
    }

    /// A viewer's report on a display of `refresh_hz`: `presented` of 60 decoded frames.
    fn presenting_on(refresh_hz: u8, presented: u16) -> Report {
        Report {
            display_refresh_hz: refresh_hz,
            ..presenting(presented)
        }
    }

    impl Owner {
        /// When the first QUALITY_STATE that names the display cap's lifting was sent.
        fn display_cap_lifted_at(&self) -> Option<i64> {
            self.actions.iter().find_map(|(at, action)| match action {
                HostAction::QualityState(state)
                    if (state.last_change, state.last_reason)
                        == (Change::FpsUp, Reason::Recovered) =>
                {
                    Some(*at)
                }
                _ => None,
            })
        }
    }

    /// viewer_busy by presentation caps the frame rate at the rung at or below the display's refresh: a viewer
    /// that does not know its refresh gives no cap, however few of its frames it presents.
    #[test]
    fn a_viewer_that_does_not_know_its_refresh_never_lowers_the_frame_rate() {
        let mut owner = Owner::new(request(2, false), false);
        owner.run(SECOND, steady);
        run_reporting(&mut owner, 5 * SECOND, presenting(30), steady);
        assert_eq!(owner.fps_cap(), 120, "{:?}", owner.sizes());
        let reasons: Vec<Reason> = owner
            .states()
            .iter()
            .map(|state| state.last_reason)
            .collect();
        assert!(!reasons.contains(&Reason::DisplayRate), "{reasons:?}");
    }

    /// Issue #814: on a 60 Hz display where the viewer's presenter is already capped at 60 fps and still drops
    /// frames (`presenter_slow`), `display_step` must step down below 60 Hz (e.g. to 30 fps) rather than no-oping
    /// and leaving `ViewerBusy` stuck forever; on a 75 Hz display the first cap is 60 Hz, and once presentation
    /// catches up the cap lifts back to the rate before it.
    #[test]
    fn presenter_slow_steps_below_60_hz_and_recovers_when_presentation_catches_up() {
        let mut owner = Owner::new(request(2, false), false);
        owner.run(SECOND, steady);
        run_reporting(&mut owner, 1500 * MS, presenting_on(60, 30), steady);
        assert_eq!(owner.fps_cap(), 30, "60 Hz busy presenter steps to 30 fps");
        let good_since = owner.now;
        while owner.fps_cap() < 60 {
            assert!(owner.now < good_since + 12 * SECOND, "{:?}", owner.sizes());
            owner.report(presenting_on(60, 60));
            owner.run(250 * MS, steady);
        }
        assert_eq!(
            owner.fps_cap(),
            60,
            "lifts back to 60 fps once presentation recovers"
        );
    }

    /// Reports from a 75 Hz display that present half of what was decoded: the display's cap, 75 to 60. Gives
    /// the time of the last report.
    fn cap_for_the_display(owner: &mut Owner) -> i64 {
        let mut last_report = owner.now;
        for _ in 0..4 {
            last_report = owner.now;
            owner.report(presenting_on(75, 30));
            owner.run(250 * MS, steady);
        }
        assert_eq!(owner.fps_cap(), 60, "{:?}", owner.sizes());
        last_report
    }

    /// viewer_busy by presentation: once presenting has been good for QUALITY_PRESENTED_OK_HOLD the display's
    /// cap is lifted, back to the frame rate in force before it.
    #[test]
    fn lifting_the_display_cap_returns_to_the_frame_rate_before_it() {
        let mut owner = Owner::new(request(2, false), false);
        owner.run(SECOND, steady);
        cap_for_the_display(&mut owner);
        let good_since = owner.now;
        while owner.fps_cap() == 60 {
            assert!(owner.now < good_since + 12 * SECOND, "{:?}", owner.sizes());
            owner.report(presenting_on(75, 60));
            owner.run(250 * MS, steady);
        }
        assert!(owner.now - good_since >= QUALITY_PRESENTED_OK_HOLD);
        assert_eq!(owner.fps_cap(), 75, "{:?}", owner.sizes());
    }

    /// viewer_busy by presentation: when bandwidth stepped down under the display's cap, lifting the cap keeps
    /// bandwidth's frame rate rather than going back to the top.
    #[test]
    fn lifting_the_display_cap_keeps_the_frame_rate_bandwidth_chose_under_it() {
        let mut owner = Owner::new(request(2, false), false);
        owner.run(SECOND, steady);
        cap_for_the_display(&mut owner);
        while owner.fps_cap() != 30 {
            assert!(owner.now < 12 * SECOND, "{:?}", owner.sizes());
            owner.report(presenting_on(75, 50));
            owner.run(250 * MS, poor(3_000_000, 0.0));
        }
        run_reporting(
            &mut owner,
            QUALITY_PRESENTED_OK_HOLD + 2 * SECOND,
            presenting_on(75, 60),
            steady,
        );
        assert!(
            owner.display_cap_lifted_at().is_some(),
            "{:?}",
            owner.states()
        );
        assert_eq!(owner.fps_cap(), 30, "{:?}", owner.sizes());
    }

    /// What a viewer sends counts only while fresh: when reports stop, the display's cap goes once the newest
    /// is QUALITY_REPORT_FRESH old.
    #[test]
    fn the_display_cap_goes_when_the_reports_stop() {
        let mut owner = Owner::new(request(2, false), false);
        owner.run(SECOND, steady);
        let last_report = cap_for_the_display(&mut owner);
        owner.run(QUALITY_REPORT_FRESH + SECOND, steady);
        let lifted_at = owner.display_cap_lifted_at().expect("the cap lifted");
        assert!(
            lifted_at >= last_report + QUALITY_REPORT_FRESH,
            "lifted at {lifted_at}, the last report at {last_report}"
        );
    }

    /// A relayed or peer-relay route the viewer reports for a Tailscale path is `relayed` in any build: the rule a
    /// release host keeps, where only a Tailscale path takes the route. A development build's checks reach that rule
    /// only here, since there the route fault gives `relayed` on any path.
    #[test]
    fn a_reported_relay_on_a_tailscale_path_is_relayed_in_any_build() {
        let mut owner = Owner::new(request(2, false), false);
        owner.path_class = crate::v2::PathClass::Tailscale.code();
        owner.report(Report {
            tailscale_route: TailscaleRoute::Relayed,
            ..presenting(60)
        });
        owner.run(SECOND, steady);
        let state = *owner.states().last().expect("a state");
        assert_eq!(state.condition, Condition::Relayed, "{state:?}");
        assert!(
            state.ceiling_kbps <= QUALITY_RELAYED_CEILING / 1000,
            "{state:?}"
        );
        assert_eq!(state.fps_cap, QUALITY_RELAYED_FPS, "{state:?}");
        assert_eq!(owner.policy.limits().start_bps, QUALITY_RELAYED_START);
    }

    #[test]
    fn peer_relay_is_not_penalized_as_tcp_derp() {
        for (viewer_route, host_route) in [
            (Some(TailscaleRoute::PeerRelay), None),
            (None, Some(TailscaleRoute::PeerRelay)),
            (
                Some(TailscaleRoute::PeerRelay),
                Some(TailscaleRoute::PeerRelay),
            ),
            (
                Some(TailscaleRoute::Direct),
                Some(TailscaleRoute::PeerRelay),
            ),
        ] {
            let mut owner = Owner::new(request(2, false), false);
            owner.path_class = crate::v2::PathClass::Tailscale.code();
            owner.policy.set_host_tailscale_route(host_route);
            if let Some(route) = viewer_route {
                owner.report(Report {
                    tailscale_route: route,
                    ..presenting(60)
                });
            }
            owner.run(SECOND, steady);
            let state = *owner.states().last().expect("a state");
            assert_ne!(
                state.condition,
                Condition::Relayed,
                "viewer={viewer_route:?} host={host_route:?}: {state:?}"
            );
            assert!(
                state.ceiling_kbps > QUALITY_RELAYED_CEILING / 1000,
                "viewer={viewer_route:?} host={host_route:?}: {state:?}"
            );
            assert_eq!(
                state.fps_cap, 120,
                "viewer={viewer_route:?} host={host_route:?}: {state:?}"
            );
            assert_eq!(
                owner.policy.limits().start_bps,
                QUALITY_PEER_RELAY_START,
                "viewer={viewer_route:?} host={host_route:?}"
            );
        }
    }

    #[test]
    fn host_side_relayed_engages_derp_profile_when_viewer_reports_none_or_direct() {
        for viewer_route in [
            None,
            Some(TailscaleRoute::Unknown),
            Some(TailscaleRoute::Direct),
            Some(TailscaleRoute::PeerRelay),
        ] {
            let mut owner = Owner::new(request(2, false), false);
            owner.path_class = crate::v2::PathClass::Tailscale.code();
            owner
                .policy
                .set_host_tailscale_route(Some(TailscaleRoute::Relayed));
            if let Some(route) = viewer_route {
                owner.report(Report {
                    tailscale_route: route,
                    ..presenting(60)
                });
            }
            owner.run(SECOND, steady);
            let state = *owner.states().last().expect("a state");
            assert_eq!(
                state.condition,
                Condition::Relayed,
                "viewer={viewer_route:?}: {state:?}"
            );
            assert_eq!(
                state.ceiling_kbps,
                QUALITY_RELAYED_CEILING / 1000,
                "viewer={viewer_route:?}: {state:?}"
            );
            assert_eq!(
                state.fps_cap, QUALITY_RELAYED_FPS,
                "viewer={viewer_route:?}: {state:?}"
            );
            assert_eq!(
                owner.policy.limits().start_bps,
                QUALITY_RELAYED_START,
                "viewer={viewer_route:?}"
            );
        }
    }

    #[test]
    fn host_side_relayed_lifts_on_direct_upgrade_and_ignores_wired_media_path() {
        let mut owner = Owner::new(request(2, false), false);
        owner.path_class = crate::v2::PathClass::Tailscale.code();
        owner
            .policy
            .set_host_tailscale_route(Some(TailscaleRoute::Relayed));
        owner.run(SECOND, steady);
        let relayed_state = *owner.states().last().expect("relayed state");
        assert_eq!(relayed_state.condition, Condition::Relayed);
        assert_eq!(relayed_state.fps_cap, QUALITY_RELAYED_FPS);

        owner
            .policy
            .set_host_tailscale_route(Some(TailscaleRoute::Direct));
        owner.run(SECOND, steady);
        let direct_state = *owner.states().last().expect("direct state");
        assert_eq!(direct_state.condition, Condition::Good);
        assert_eq!(direct_state.fps_cap, 120);
        assert!(direct_state.ceiling_kbps > QUALITY_RELAYED_CEILING / 1000);

        let mut wired = Owner::new(request(2, false), false);
        wired.path_class = crate::v2::PathClass::Wired.code();
        wired
            .policy
            .set_host_tailscale_route(Some(TailscaleRoute::Relayed));
        wired.run(SECOND, steady);
        let wired_state = *wired.states().last().expect("wired state");
        assert_eq!(
            wired_state.condition == Condition::Relayed,
            is_development_build()
        );
    }

    /// A scale requested before the owner reported any capture is still the reason of the size it gives once
    /// a capture comes: the first SetQuality for the person's scale is theirs, not the window's.
    #[test]
    fn a_scale_requested_before_the_first_capture_keeps_its_reason() {
        let mut policy = QualityPolicy::default();
        policy.enable();
        let evaluate = |policy: &mut QualityPolicy, now: i64| {
            policy.evaluate(&Inputs {
                now_us: now,
                changed_captures: 0,
                path_class: 0,
                live: None,
            });
        };
        let request = Request {
            manual: true,
            scale_permille: 300,
            ..request(2, false)
        };
        policy.request(request, SECOND);
        evaluate(&mut policy, SECOND);
        let capture = Capture {
            native_width: 2560,
            native_height: 1600,
            fit_width: 2560,
            fit_height: 1600,
            width: 2560,
            height: 1600,
            rate_hz: 120,
        };
        policy.set_capture(SECOND + STEP, capture);
        evaluate(&mut policy, SECOND + STEP);
        let mut is_sized = false;
        let mut reasons = Vec::new();
        while let Some(action) = policy.poll() {
            match action {
                HostAction::SetQuality { .. } => is_sized = true,
                HostAction::QualityState(state) => {
                    reasons.push((state.last_change, state.last_reason));
                }
                _ => {}
            }
        }
        assert!(is_sized);
        assert_eq!(
            reasons.last(),
            Some(&(Change::SizeDown, Reason::Requested)),
            "{reasons:?}"
        );
    }

    /// An owner that applies a size later than QUALITY_SWITCH_WAIT still applies the policy's change: the
    /// state keeps that change's reason and does not call it the window's. A new viewport fit is the window's.
    #[test]
    fn a_size_applied_late_keeps_the_reason_of_the_step() {
        let mut owner = Owner::new(request(2, false), false);
        owner.apply_after = QUALITY_SWITCH_WAIT + 500 * MS;
        owner.run(8 * SECOND, poor(5_500_000, 0.0));
        owner.run(6 * SECOND, poor(4_000_000, 0.0));
        assert!(
            owner.size_changes().len() >= 2,
            "{:?}",
            owner.size_changes()
        );
        let reasons: Vec<(Change, Reason)> = owner
            .states()
            .iter()
            .map(|state| (state.last_change, state.last_reason))
            .collect();
        assert!(
            reasons.iter().all(|(_, reason)| *reason != Reason::Window),
            "{reasons:?}"
        );
        assert!(
            reasons.contains(&(Change::SizeDown, Reason::Bandwidth)),
            "{reasons:?}"
        );
        owner.run(2 * SECOND, steady);
        owner.capture = Capture {
            fit_width: 1280,
            fit_height: 800,
            width: 1280,
            height: 800,
            ..owner.capture
        };
        owner.policy.set_capture(owner.now, owner.capture);
        owner.run(SECOND, steady);
        assert_eq!(
            owner.states().last().map(|state| state.last_reason),
            Some(Reason::Window)
        );
    }

    /// "Auto policy", activity: what the encoder's count grew by across a gap in the host's reports is no activity of
    /// the screen. The host reports the count every 100 ms while capture runs and none between attempts, so its first
    /// report of an attempt carries every capture of the gap before it. A text page of 8 captures a second whose
    /// next attempt starts 5 s after the last one stays quiet there, and bandwidth lowers its frame rate first;
    /// before, the 40 captures of the gap read as 28 a second over the 2 s after it, and the size went first. A
    /// screen of 40 a second still reads active from the reports of the attempt alone.
    #[test]
    fn captures_counted_across_a_gap_in_the_reports_are_no_activity() {
        for (per_second, expect_active) in [(8, false), (40, true)] {
            let mut owner = Owner::new(request(2, false), false);
            let start = owner.now;
            let submitted = |now: i64| ((now - start) * per_second / SECOND) as u64;
            let run = |owner: &mut Owner, duration: i64, live: Option<Live>| {
                let until = owner.now + duration;
                while owner.now < until {
                    if live.is_some() {
                        owner
                            .policy
                            .encoder_load(owner.now, submitted(owner.now), 0);
                    }
                    owner.policy.evaluate(&Inputs {
                        now_us: owner.now,
                        changed_captures: 0,
                        path_class: 0,
                        live,
                    });
                    while let Some(action) = owner.policy.poll() {
                        owner.actions.push((owner.now, action));
                    }
                    owner.now += STEP;
                }
            };
            let capture = owner.capture;
            run(&mut owner, SECOND, Some(steady(&capture)));
            run(&mut owner, 5 * SECOND, None);
            run(&mut owner, 4 * SECOND, Some(poor(2_000_000, 0.0)(&capture)));
            let sizes = owner.sizes();
            let first = sizes.first().map(|(_, permille, fps)| (*permille, *fps));
            if expect_active {
                assert!(
                    matches!(first, Some((permille, 0)) if permille < 1000),
                    "{per_second} a second: {sizes:?}"
                );
            } else {
                assert_eq!(first, Some((1000, 60)), "{per_second} a second: {sizes:?}");
            }
        }
    }

    /// Bandwidth size step-down jumps directly to the highest lower rung whose down threshold
    /// fits `min(target_bps, carry_cap_bps)` in a single size change (1 keyframe / reconfigure)
    /// instead of stepping down one rung at a time, and still climbs back cleanly afterwards.
    #[test]
    fn bandwidth_step_down_jumps_directly_to_fitting_rung_in_one_change() {
        // Priority 0 is always active (size drops first) with down threshold 4 Mbps/MP on 2560x1600:
        // rungs [1000, 850, 700, 600, 500] need [16.38, 11.84, 8.03, 5.90, 4.10] Mbps.
        for (target_bps, carry_cap_bps, expected_permille) in
            [(10_000_000, 6_000_000, 600), (2_000_000, 2_000_000, 500)]
        {
            let mut owner = Owner::new(request(0, false), false);
            owner.run(3 * SECOND, move |_| Live {
                target_bps,
                limited: true,
                carry_cap_bps,
                ..Live::default()
            });
            let changes = owner.size_changes();
            assert_eq!(
                changes.len(),
                1,
                "target={target_bps} carry={carry_cap_bps}: expected 1 jump, got {changes:?}"
            );
            assert_eq!(
                changes[0].1, expected_permille,
                "target={target_bps} carry={carry_cap_bps}: {changes:?}"
            );
            assert_eq!(owner.policy.stats().size_downs, 1);
            // Recovery still steps back up cleanly to full scale.
            owner.run(60 * SECOND, good);
            assert_eq!(
                owner.size_changes().last().map(|(_, permille)| *permille),
                Some(1000)
            );
        }
    }

    /// `decoder_slow` scales with the active frame interval (`0.75 * frame_interval`), matching
    /// `encode_slow`, and uses the report's own `display_refresh_hz` immediately:
    /// 9 ms triggers at 120 fps (> 6.25 ms) but not at 60 fps (<= 12.5 ms);
    /// 20 ms triggers at 60 fps (> 12.5 ms) but not at 30 fps (<= 25 ms);
    /// 26 ms triggers at 30 fps.
    #[test]
    fn decoder_slow_threshold_scales_with_frame_interval() {
        for (refresh_hz, decode_p90, expect_busy) in [
            (120, 90, true),
            (60, 90, false),
            (60, 200, true),
            (30, 200, false),
            (30, 260, true),
        ] {
            let mut owner = Owner::new(request(2, false), false);
            let report = Report {
                decode_p90,
                ..presenting_on(refresh_hz, 60)
            };
            run_reporting(&mut owner, 1500 * MS, report, steady);
            let state = *owner.states().last().expect("a state");
            assert_eq!(
                state.condition == Condition::ViewerBusy,
                expect_busy,
                "refresh={refresh_hz}Hz decode_p90={decode_p90}: {state:?}"
            );
            assert_eq!(
                !owner.size_changes().is_empty(),
                expect_busy,
                "refresh={refresh_hz}Hz decode_p90={decode_p90}: {:?}",
                owner.size_changes()
            );
        }
    }

    /// FPS-scaled thresholds, 60 -> 30 fps interleaving below 6 Mbps, and split healthy (960 px)
    /// vs congestion (640 px below 1.5 Mbps) floors.
    #[test]
    fn fps_scaled_thresholds_interleave_30fps_below_6mbps_and_unlock_640px_below_1500kbps() {
        // Active 1920x1080@60 Hz stream at priority 2 on a 3.8 Mbps link:
        // first drops size (1000 -> 850, which needs ~4.5 Mbps at 60 fps), then interleaves
        // 60 -> 30 fps before shrinking further, and FPS-scaled 30 fps threshold (~2.8 Mbps)
        // relieves pressure so resolution holds at 850 (1632x918).
        let mut policy = QualityPolicy::default();
        policy.enable();
        let mut now = SECOND;
        policy.request(request(2, false), now);
        let mut capture = Capture {
            native_width: 1920,
            native_height: 1080,
            fit_width: 1920,
            fit_height: 1080,
            width: 1920,
            height: 1080,
            rate_hz: 60,
        };
        policy.set_capture(now, capture);
        let mut steps = Vec::new();
        let mut captures = 0u64;
        for _ in 0..80 {
            captures += 6; // 60 captures/s (active)
            policy.evaluate(&Inputs {
                now_us: now,
                changed_captures: captures,
                path_class: 0,
                live: Some(poor(3_800_000, 0.0)(&capture)),
            });
            while let Some(action) = policy.poll() {
                if let HostAction::SetQuality {
                    long_edge_permille,
                    max_fps,
                } = action
                {
                    steps.push((long_edge_permille, max_fps));
                    let long = (1920 * u32::from(long_edge_permille) / 1000).max(640);
                    capture.width = long / 2 * 2;
                    capture.height = (long * 1080 / 1920) / 2 * 2;
                    policy.set_capture(now, capture);
                }
            }
            now += STEP;
        }
        assert_eq!(
            steps,
            vec![(850, 0), (850, 30)],
            "expected 1 size step then 60->30 fps interleave relieving pressure"
        );

        // Sustained < 1.5 Mbps unlocks the 640 px congestion floor (permille 334 on 1920),
        // while `floor_long_edge` in QUALITY_STATE still reports the healthy 960 px floor.
        for _ in 0..120 {
            captures += 6;
            policy.evaluate(&Inputs {
                now_us: now,
                changed_captures: captures,
                path_class: 0,
                live: Some(poor(800_000, 0.0)(&capture)),
            });
            while let Some(action) = policy.poll() {
                if let HostAction::SetQuality {
                    long_edge_permille,
                    max_fps,
                } = action
                {
                    steps.push((long_edge_permille, max_fps));
                    let long = (1920 * u32::from(long_edge_permille) / 1000).max(640);
                    capture.width = long / 2 * 2;
                    capture.height = (long * 1080 / 1920) / 2 * 2;
                    policy.set_capture(now, capture);
                }
            }
            now += STEP;
        }
        assert!(
            steps.iter().any(|&(permille, _)| permille == 334),
            "sustained < 1.5 Mbps should unlock 640 px congestion floor (334 permille): {steps:?}"
        );
    }
}
