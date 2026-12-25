//! Where a session's quality stands (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`,
//! "Facade, shell and persistence", "Stats and reasons" and "Poor-connection notice"): what
//! the session asked for, the newest QUALITY_STATE, and the notice, as the facade's threads
//! and the session's own share them.
//!
//! A QUALITY_STATE is not range-checked by its codec: a size, a frame-rate cap or a native
//! edge can be 0, so nothing here divides by one unchecked, and a 0 is a number the host did
//! not report. A state's serial is compared with the one asked for by equality alone, since
//! serials wrap, and the first state of a session (serial 0) echoes nothing.

use super::notice::{NoticeInputs, NoticeMachine};
use super::sender::next_serial;
use crate::facade::{
    QualityAvailability, QualityChange, QualityClamped, QualityCondition, QualityLive, QualityMode,
    QualityNotice, QualityReason, QualitySettings, QualityStatus, SessionStats, SoundPoint,
};
use rdx_input::quality::{self as wire, Change, Condition, Reason, State};
use std::time::Duration;

/// Toward a host without `quality`, the loss over an interval from which the core calls the
/// connection `lossy`: the host policy's own threshold ("Auto policy", p_level ≥ 1 %).
const LOSSY_AT: f64 = 0.01;
/// The host never captures below this long edge, unless its display is smaller ("Controls",
/// Resolution).
const FLOOR_LONG_EDGE: u32 = 960;

/// The newest QUALITY_STATE, and when it arrived on the core's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Received {
    pub state: State,
    pub at: Duration,
}

impl Received {
    /// The age of the host's last change at `now`: its age when the state was sent and the
    /// time since. Computed when asked, so that it does not stand still between states.
    pub(crate) fn last_change_age_ms(&self, now: Duration) -> u32 {
        let since = now.saturating_sub(self.at).as_millis();
        u32::try_from(u128::from(self.state.last_change_age_ms) + since).unwrap_or(u32::MAX)
    }
}

/// What the session's thread knows at a tick of the notice, beside what the cell holds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Facts {
    pub now_us: i64,
    pub first_presented_us: Option<i64>,
    pub harmful_recovery_at_us: Option<i64>,
    pub picture_delay_p50_us: Option<u32>,
    pub loss_fraction: Option<f64>,
    /// The tunnel to the host is relayed, by a relay of Tailscale's or another device.
    pub is_relayed: bool,
}

/// A session's quality, behind the lock the facade's threads and the session's share.
pub(crate) struct QualityCell {
    /// What the session asks for.
    pub requested: QualitySettings,
    /// The serial of `requested`'s preference fields. Never 0.
    pub serial: u16,
    pub availability: QualityAvailability,
    pub received: Option<Received>,
    /// A request went out: what it asked is pending until a state echoes its serial.
    pub has_sent: bool,
    /// The starting settings were settled: the saved ones were read, or there are none.
    pub is_resolved: bool,
    /// A facade call chose the settings before they were settled: those win.
    pub is_chosen: bool,
    /// Nothing of this session's settings is saved (`StartOptions::forget_quality`).
    pub forgets: bool,
    /// The settings asked for are to be saved for the host: they were chosen, or given as
    /// flags, and the session does not forget them.
    pub saves_settings: bool,
    /// What a host with no entry starts with, for an entry that is saved only for its
    /// notice choice.
    pub fallback: QualitySettings,
    /// Something is to be saved that was not yet.
    pub wants_save: bool,
    pub is_over: bool,
    pub is_panel_open: bool,
    pub is_toolbar_shown: bool,
    /// "Don't show again for this host", as saved or chosen in this session.
    pub are_host_notices_off: bool,
    /// The view's size in device pixels, where the host takes it, for the window fit.
    pub view: Option<(u16, u16)>,
    pub machine: NoticeMachine,
    /// The notice the shell was given and not yet told the end of.
    pub shown: Option<QualityNotice>,
    /// The inputs of the last tick, for a tick a facade call makes.
    pub inputs: NoticeInputs,
    /// The status the shell was given last, its age left out.
    pub told: Option<QualityStatus>,
}

impl QualityCell {
    pub(crate) fn new(requested: QualitySettings, forgets: bool) -> Self {
        Self {
            requested,
            serial: 1,
            availability: QualityAvailability::Unknown,
            received: None,
            has_sent: false,
            is_resolved: false,
            is_chosen: false,
            forgets,
            saves_settings: false,
            fallback: QualitySettings::default(),
            wants_save: false,
            is_over: false,
            is_panel_open: false,
            is_toolbar_shown: false,
            are_host_notices_off: false,
            view: None,
            machine: NoticeMachine::default(),
            shown: None,
            inputs: NoticeInputs::default(),
            told: None,
        }
    }

    /// The session asks for `settings` from here on. A change of anything but the filter,
    /// which applies in the viewer alone, is a new request with the next serial.
    pub(crate) fn choose(&mut self, settings: QualitySettings) {
        let as_before = QualitySettings {
            filter: self.requested.filter,
            ..settings
        };
        if as_before != self.requested {
            self.serial = next_serial(self.serial);
        }
        self.requested = settings;
    }

    /// Where quality stands at `now`.
    pub(crate) fn status(&self, now: Duration) -> QualityStatus {
        let echoed = self.received.map(|received| received.state.serial);
        let pending = self.availability == QualityAvailability::Available
            && self.has_sent
            && echoed != Some(self.serial);
        let base = QualityStatus {
            availability: self.availability,
            pending,
            ..QualityStatus::unknown(self.requested)
        };
        match self.received {
            Some(received) => from_state(base, &received, self.view, now),
            None => base,
        }
    }

    /// The status the shell is to be given, when it differs from the one it was given last
    /// in anything but the age.
    pub(crate) fn changed_status(&mut self, now: Duration) -> Option<QualityStatus> {
        let status = self.status(now);
        let ageless = QualityStatus {
            last_change_age_ms: None,
            ..status
        };
        if self.told == Some(ageless) {
            return None;
        }
        self.told = Some(ageless);
        Some(status)
    }

    /// The notice machine's inputs from `facts` and what the cell holds.
    pub(crate) fn notice_inputs(&self, facts: &Facts) -> NoticeInputs {
        let base = NoticeInputs {
            now_us: facts.now_us,
            first_presented_us: facts.first_presented_us,
            is_manual: self.requested.mode == QualityMode::Manual,
            picture_delay_p50_us: facts.picture_delay_p50_us,
            harmful_recovery_at_us: facts.harmful_recovery_at_us,
            loss_fraction: facts.loss_fraction,
            is_toolbar_shown: self.is_toolbar_shown,
            is_panel_open: self.is_panel_open,
            are_host_notices_off: self.are_host_notices_off,
            ..NoticeInputs::default()
        };
        match (self.availability, self.received) {
            (QualityAvailability::Available, Some(Received { state, .. })) => NoticeInputs {
                condition: Some(condition(state.condition)),
                capture_long_edge: known(long_edge(state.capture_width, state.capture_height)),
                fit_long_edge: fit_long_edge(&state, self.view),
                fps_cap: known(u32::from(state.fps_cap)),
                last_reason: Some(reason(state.last_reason)),
                sound_point: state.sound.map(sound),
                ..base
            },
            // A host without `quality` says nothing of its policy: the core classifies from
            // its own numbers, and knows nothing of sizes, caps or reasons. Its controls are
            // disabled, so the notice never offers Switch to Auto toward it.
            (QualityAvailability::HostUnsupported, _) => NoticeInputs {
                condition: Some(classify(facts)),
                is_manual: false,
                ..base
            },
            _ => base,
        }
    }

    /// The session's numbers gain what the newest state says.
    pub(crate) fn fill(&self, stats: &mut SessionStats, now: Duration) {
        let Some(received) = self.received else {
            return;
        };
        let state = received.state;
        stats.host_target_bitrate_bps = Some(u64::from(state.target_bitrate_kbps) * 1000);
        stats.host_fps_cap = known(u32::from(state.fps_cap));
        stats.host_capture_width = known(u32::from(state.capture_width));
        stats.host_capture_height = known(u32::from(state.capture_height));
        stats.host_max_qp = Some(u32::from(state.max_qp));
        stats.quality_condition = Some(condition(state.condition));
        stats.quality_last_change = Some(change(state.last_change));
        stats.quality_last_reason = Some(reason(state.last_reason));
        stats.quality_last_change_age_ms = Some(received.last_change_age_ms(now));
    }
}

/// `classify` toward a host without `quality`: relayed from the route, lossy from the loss,
/// otherwise limited by bandwidth.
fn classify(facts: &Facts) -> QualityCondition {
    if facts.is_relayed {
        QualityCondition::Relayed
    } else if facts.loss_fraction.is_some_and(|loss| loss >= LOSSY_AT) {
        QualityCondition::Lossy
    } else {
        QualityCondition::BandwidthLimited
    }
}

fn known(value: u32) -> Option<u32> {
    Some(value).filter(|value| *value != 0)
}

fn long_edge(width: u16, height: u16) -> u32 {
    u32::from(width.max(height))
}

/// The long edge of the window fit: the host display's native pixels fitted into the view,
/// no larger than native and no smaller than the floor, or native where the host takes no
/// view. None while the native size is not known.
fn fit_long_edge(state: &State, view: Option<(u16, u16)>) -> Option<u32> {
    let (native_width, native_height) = (state.native_width, state.native_height);
    if native_width == 0 || native_height == 0 {
        return None;
    }
    let native = long_edge(native_width, native_height);
    let Some((width, height)) = view.filter(|(width, height)| *width != 0 && *height != 0) else {
        return Some(native);
    };
    // The scale is the smaller of the two edges' ratios, at most 1: no upscaling.
    let by_width = u64::from(width) * u64::from(native) / u64::from(native_width);
    let by_height = u64::from(height) * u64::from(native) / u64::from(native_height);
    let fitted = by_width.min(by_height).min(u64::from(native));
    let floor = u64::from(FLOOR_LONG_EDGE.min(native));
    u32::try_from(fitted.max(floor)).ok()
}

/// What the host has in force, from its newest state.
fn from_state(
    base: QualityStatus,
    received: &Received,
    view: Option<(u16, u16)>,
    now: Duration,
) -> QualityStatus {
    let state = &received.state;
    let native = long_edge(state.native_width, state.native_height);
    let fit_permille = fit_long_edge(state, view)
        .filter(|_| native != 0)
        .and_then(|fit| u16::try_from(u64::from(fit) * 1000 / u64::from(native)).ok());
    QualityStatus {
        native_width: known(u32::from(state.native_width)),
        native_height: known(u32::from(state.native_height)),
        capture_width: known(u32::from(state.capture_width)),
        capture_height: known(u32::from(state.capture_height)),
        fit_permille,
        fps_cap: known(u32::from(state.fps_cap)),
        max_qp: Some(u32::from(state.max_qp)),
        target_bitrate_kbps: Some(state.target_bitrate_kbps),
        ceiling_kbps: Some(state.ceiling_kbps),
        clamped: QualityClamped {
            size: state.size_clamped,
            fps: state.fps_clamped,
            bitrate: state.bitrate_clamped,
        },
        condition: Some(condition(state.condition)),
        last_change: Some(change(state.last_change)),
        last_reason: Some(reason(state.last_reason)),
        last_change_age_ms: Some(received.last_change_age_ms(now)),
        live: QualityLive {
            size: state.live_size,
            max_qp: state.live_max_qp,
            fps: state.live_fps,
        },
        sound_point: state.sound.map(sound),
        ..base
    }
}

pub(crate) fn condition(condition: Condition) -> QualityCondition {
    use QualityCondition as C;
    match condition {
        Condition::Good => C::Good,
        Condition::BandwidthLimited => C::BandwidthLimited,
        Condition::Lossy => C::Lossy,
        Condition::HighJitter => C::HighJitter,
        Condition::Relayed => C::Relayed,
        Condition::HostBusy => C::HostBusy,
        Condition::ViewerBusy => C::ViewerBusy,
        Condition::Metered => C::Metered,
        Condition::Other(number) => C::Other(number),
    }
}

pub(crate) fn change(change: Change) -> QualityChange {
    use QualityChange as C;
    match change {
        Change::None => C::NoChange,
        Change::SizeDown => C::SizeDown,
        Change::SizeUp => C::SizeUp,
        Change::FpsDown => C::FpsDown,
        Change::FpsUp => C::FpsUp,
        Change::Sharper => C::Sharper,
        Change::Softer => C::Softer,
        Change::CeilingDown => C::CeilingDown,
        Change::CeilingUp => C::CeilingUp,
        Change::Other(number) => C::Other(number),
    }
}

pub(crate) fn reason(reason: Reason) -> QualityReason {
    use QualityReason as R;
    match reason {
        Reason::None => R::NoReason,
        Reason::Requested => R::Requested,
        Reason::Window => R::Window,
        Reason::Bandwidth => R::Bandwidth,
        Reason::Loss => R::Loss,
        Reason::Relay => R::Relay,
        Reason::EncoderSlow => R::EncoderSlow,
        Reason::DecoderSlow => R::DecoderSlow,
        Reason::DisplayRate => R::DisplayRate,
        Reason::Metered => R::Metered,
        Reason::Recovered => R::Recovered,
        Reason::ProbeFailed => R::ProbeFailed,
        Reason::HostLimit => R::HostLimit,
        Reason::Other(number) => R::Other(number),
    }
}

fn sound(point: wire::SoundPoint) -> SoundPoint {
    match point {
        wire::SoundPoint::Full => SoundPoint::Full,
        wire::SoundPoint::Reduced => SoundPoint::Reduced,
        wire::SoundPoint::Paused => SoundPoint::Paused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A state as a host of this step sends one: 2560x1600 captured at 1280x800, serial 7.
    fn a_state() -> State {
        State {
            manual: false,
            size_clamped: false,
            fps_clamped: true,
            bitrate_clamped: false,
            size_change_pending: false,
            sound: None,
            serial: 7,
            native_width: 2560,
            native_height: 1600,
            capture_width: 1280,
            capture_height: 800,
            fps_cap: 60,
            max_qp: 36,
            target_bitrate_kbps: 12_000,
            ceiling_kbps: 40_000,
            fec_percent: 10,
            condition: Condition::BandwidthLimited,
            last_change: Change::SizeDown,
            last_reason: Reason::Bandwidth,
            last_change_age_ms: 1500,
            floor_long_edge: 960,
            fps_bound: 120,
            live_size: true,
            live_max_qp: true,
            live_fps: true,
        }
    }

    fn available(state: Option<State>) -> QualityCell {
        let mut cell = QualityCell::new(QualitySettings::default(), false);
        cell.availability = QualityAvailability::Available;
        cell.received = state.map(|state| Received {
            state,
            at: Duration::from_secs(10),
        });
        cell
    }

    #[test]
    fn a_state_says_what_the_host_has_in_force_and_its_age_runs_on_until_the_next() {
        let mut cell = available(Some(a_state()));
        cell.view = Some((1920, 1200));
        let status = cell.status(Duration::from_millis(10_250));
        assert_eq!(
            (status.capture_width, status.capture_height),
            (Some(1280), Some(800))
        );
        assert_eq!(status.fit_permille, Some(750), "1920 of 2560");
        assert_eq!(status.condition, Some(QualityCondition::BandwidthLimited));
        assert_eq!(status.last_change, Some(QualityChange::SizeDown));
        assert_eq!(status.last_reason, Some(QualityReason::Bandwidth));
        assert_eq!(status.last_change_age_ms, Some(1750));
        assert!(status.clamped.fps && !status.clamped.size);

        let mut stats = SessionStats::default();
        cell.fill(&mut stats, Duration::from_secs(12));
        assert_eq!(stats.host_target_bitrate_bps, Some(12_000_000));
        assert_eq!(stats.host_fps_cap, Some(60));
        assert_eq!(stats.host_max_qp, Some(36));
        assert_eq!(stats.quality_last_change_age_ms, Some(3500));
    }

    /// The codec does not range-check a state: zeros say nothing, and nothing divides by
    /// one.
    #[test]
    fn a_state_of_zeros_is_numbers_not_reported() {
        let zeros = State {
            native_width: 0,
            native_height: 0,
            capture_width: 0,
            capture_height: 0,
            fps_cap: 0,
            fec_percent: 255,
            condition: Condition::Other(200),
            ..a_state()
        };
        let mut cell = available(Some(zeros));
        cell.view = Some((0, 0));
        let status = cell.status(Duration::from_secs(10));
        assert_eq!((status.native_width, status.capture_width), (None, None));
        assert_eq!((status.fit_permille, status.fps_cap), (None, None));
        assert_eq!(status.condition, Some(QualityCondition::Other(200)));
        let inputs = cell.notice_inputs(&Facts::default());
        assert_eq!(
            (inputs.capture_long_edge, inputs.fit_long_edge),
            (None, None)
        );
    }

    #[test]
    fn the_fit_is_native_in_the_view_never_above_native_nor_below_the_floor() {
        let fit = |view| fit_long_edge(&a_state(), view);
        assert_eq!(fit(None), Some(2560), "a host that takes no view");
        assert_eq!(fit(Some((3840, 2400))), Some(2560), "no upscaling");
        assert_eq!(
            fit(Some((1280, 1600))),
            Some(1280),
            "the narrower edge decides"
        );
        assert_eq!(fit(Some((640, 400))), Some(960), "the floor");
        let small = State {
            native_width: 800,
            native_height: 600,
            ..a_state()
        };
        assert_eq!(fit_long_edge(&small, Some((400, 300))), Some(800));
    }

    /// Pending holds from the first request until a state echoes its serial; the first
    /// state, of serial 0, echoes nothing.
    #[test]
    fn a_request_is_pending_until_a_state_echoes_its_serial() {
        let mut cell = available(None);
        assert!(!cell.status(Duration::ZERO).pending, "nothing was asked");
        cell.has_sent = true;
        cell.serial = 7;
        assert!(cell.status(Duration::ZERO).pending);
        cell.received = Some(Received {
            state: State {
                serial: 0,
                ..a_state()
            },
            at: Duration::ZERO,
        });
        assert!(
            cell.status(Duration::ZERO).pending,
            "serial 0 echoes nothing"
        );
        cell.received = Some(Received {
            state: a_state(),
            at: Duration::ZERO,
        });
        assert!(!cell.status(Duration::ZERO).pending);
        cell.availability = QualityAvailability::HostUnsupported;
        cell.serial = 8;
        assert!(!cell.status(Duration::ZERO).pending, "nothing goes to it");
    }

    /// The filter is the viewer's alone: changing it asks the host for nothing new.
    #[test]
    fn a_new_serial_for_every_change_but_the_filters() {
        let mut cell = available(None);
        let sharp = QualitySettings {
            filter: crate::facade::QualityFilter::Sharp,
            ..QualitySettings::default()
        };
        cell.choose(sharp);
        assert_eq!((cell.serial, cell.requested), (1, sharp));
        cell.choose(QualitySettings {
            max_fps: 30,
            ..sharp
        });
        assert_eq!(cell.serial, 2);
        cell.choose(QualitySettings {
            max_fps: 30,
            ..sharp
        });
        assert_eq!(cell.serial, 2, "the same settings again");
        cell.serial = u16::MAX;
        cell.choose(sharp);
        assert_eq!(cell.serial, 1, "past 0");
    }

    #[test]
    fn the_shell_is_told_a_status_only_when_more_than_its_age_changed() {
        let mut cell = available(Some(a_state()));
        assert!(cell.changed_status(Duration::from_secs(10)).is_some());
        assert_eq!(
            cell.changed_status(Duration::from_secs(30)),
            None,
            "only older"
        );
        cell.received = Some(Received {
            state: State {
                fps_cap: 30,
                ..a_state()
            },
            at: Duration::from_secs(31),
        });
        assert!(cell.changed_status(Duration::from_secs(31)).is_some());
    }

    /// Toward a host without `quality` the condition is the core's own; toward one with it,
    /// the state's, with the sizes, cap, reason and sound point beside it.
    #[test]
    fn the_notice_takes_the_hosts_condition_or_classifies_without_one() {
        let mut cell = QualityCell::new(QualitySettings::default(), false);
        cell.availability = QualityAvailability::HostUnsupported;
        let facts = |loss, is_relayed| Facts {
            loss_fraction: loss,
            is_relayed,
            ..Facts::default()
        };
        let classified = |cell: &QualityCell, facts| cell.notice_inputs(&facts).condition;
        use QualityCondition as C;
        assert_eq!(classified(&cell, facts(Some(0.2), true)), Some(C::Relayed));
        assert_eq!(classified(&cell, facts(Some(0.01), false)), Some(C::Lossy));
        assert_eq!(
            classified(&cell, facts(Some(0.009), false)),
            Some(C::BandwidthLimited)
        );
        assert_eq!(
            classified(&cell, facts(None, false)),
            Some(C::BandwidthLimited)
        );
        let inputs = cell.notice_inputs(&facts(None, false));
        assert_eq!((inputs.capture_long_edge, inputs.fps_cap), (None, None));
        // The controls are disabled toward such a host, so a manual choice never offers
        // Switch to Auto there.
        cell.requested.mode = QualityMode::Manual;
        assert!(!cell.notice_inputs(&facts(Some(0.2), false)).is_manual);

        let mut cell = available(Some(State {
            sound: Some(wire::SoundPoint::Paused),
            ..a_state()
        }));
        cell.view = Some((2560, 1600));
        let inputs = cell.notice_inputs(&facts(Some(0.5), true));
        assert_eq!(inputs.condition, Some(C::BandwidthLimited));
        assert_eq!(
            (
                inputs.capture_long_edge,
                inputs.fit_long_edge,
                inputs.fps_cap
            ),
            (Some(1280), Some(2560), Some(60))
        );
        assert_eq!(inputs.sound_point, Some(SoundPoint::Paused));
        assert_eq!(
            available(None).notice_inputs(&Facts::default()).condition,
            None
        );
    }
}
