//! When the poor-connection notice is shown and withdrawn
//! (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`, "Poor-connection notice"):
//! a pure machine on the session's clock, which the session ticks with what it knows and
//! which says what `SessionEvents::on_notice` is to give.
//!
//! Declared by unit q0 (contracts), filled by unit q8. The session's wiring is unit q7's.

use rdx_direct_media::{NOTICE_DELAY_MS, NOTICE_GRACE, NOTICE_HOLD};

use crate::facade::{
    NoticeAction, NoticeScope, QualityCondition, QualityNotice, QualityReason, SoundPoint,
};

/// What the session knows at one tick. A number not known yet is None.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NoticeInputs {
    /// The session's clock, microseconds.
    pub now_us: i64,
    /// When the first frame was presented; no notice within `NOTICE_GRACE` of it.
    pub first_presented_us: Option<i64>,
    /// The newest QUALITY_STATE's condition, or, toward a host without `quality`, the one
    /// the core classified from its own numbers.
    pub condition: Option<QualityCondition>,
    /// The settings asked for are manual.
    pub is_manual: bool,
    /// Picture delay, p50 over the interval.
    pub picture_delay_p50_us: Option<u32>,
    /// When the session last entered Recovering through `loss_storm`, `no_video` or
    /// `liveness_timeout`.
    pub harmful_recovery_at_us: Option<i64>,
    /// Loss over the interval, 0 to 1.
    pub loss_fraction: Option<f64>,
    /// The capture's long edge and the window fit's, in pixels.
    pub capture_long_edge: Option<u32>,
    pub fit_long_edge: Option<u32>,
    /// The newest QUALITY_STATE's frame-rate cap, and its last reason.
    pub fps_cap: Option<u32>,
    pub last_reason: Option<QualityReason>,
    pub sound_point: Option<SoundPoint>,
    /// No notice is shown while the pill or the quality panel is.
    pub is_toolbar_shown: bool,
    pub is_panel_open: bool,
    /// "Don't show again for this host" was chosen before.
    pub are_host_notices_off: bool,
}

/// How long a notice stays up.
const SHOWN_FOR: i64 = 8 * SECOND;
/// The least time between two notices.
const MIN_GAP: i64 = 60 * SECOND;
/// The least time before the same reason is raised again.
const REASON_GAP: i64 = 5 * 60 * SECOND;
/// The most notices of one session.
const MAX_PER_SESSION: usize = 3;
/// A recovery through `loss_storm`, `no_video` or `liveness_timeout` is harm this long.
const RECOVERY_WINDOW: i64 = 10 * SECOND;
/// Loss at or above this, for `NOTICE_HOLD`, is harm.
const LOSS_HARM: f64 = 0.03;
/// In auto, a picture this small a share of the fit (percent) or a cap of
/// `HARM_FPS_CAP`, for `DEGRADED_HOLD`, is harm.
const HARM_EDGE_PERCENT: u64 = 60;
const HARM_FPS_CAP: u32 = 15;
const DEGRADED_HOLD: i64 = 10 * SECOND;
const SECOND: i64 = 1_000_000;

/// The notice of one session: what is shown, how long each condition and harm has held,
/// and what the limits and dismissals remember.
#[derive(Debug, Default)]
pub struct NoticeMachine {
    shown: Option<Shown>,
    condition: Option<(QualityCondition, i64)>,
    delay_since: Option<i64>,
    loss_since: Option<i64>,
    degraded_since: Option<i64>,
    /// When each reason was raised, oldest first; its length is the count of the session.
    raised: Vec<(QualityCondition, i64)>,
    silenced: Vec<QualityCondition>,
    is_host_silenced: bool,
}

#[derive(Debug, Clone, Copy)]
struct Shown {
    reason: QualityCondition,
    since_us: i64,
}

impl NoticeMachine {
    /// One tick: Some when what is shown changes, with the notice to show or None to
    /// withdraw it; None when nothing changes.
    pub fn tick(&mut self, inputs: &NoticeInputs) -> Option<Option<QualityNotice>> {
        let now = inputs.now_us;
        self.track(inputs);
        let reason = self.condition.map(|(reason, _)| reason);
        let is_covered =
            inputs.is_panel_open || inputs.is_toolbar_shown || self.is_silenced_for_host(inputs);
        if let Some(shown) = self.shown {
            let is_over =
                reason != Some(shown.reason) || is_covered || now - shown.since_us >= SHOWN_FOR;
            if !is_over {
                return None;
            }
            self.shown = None;
            return Some(None);
        }
        if is_covered || !self.is_ready(inputs) {
            return None;
        }
        let reason = reason?;
        self.raised.push((reason, now));
        self.shown = Some(Shown {
            reason,
            since_us: now,
        });
        Some(Some(QualityNotice {
            reason,
            action: action_for(reason, inputs.is_manual),
        }))
    }

    /// The notice shown was dismissed for `scope`; with none shown nothing is silenced.
    pub fn dismiss(&mut self, scope: NoticeScope) {
        let Some(shown) = self.shown.take() else {
            return;
        };
        match scope {
            NoticeScope::Session => self.silenced.push(shown.reason),
            NoticeScope::Host => self.is_host_silenced = true,
        }
    }

    /// The notice shown is taken down without silencing its reason: its action was taken.
    /// The limits still count it.
    pub fn withdraw(&mut self) {
        self.shown = None;
    }

    fn is_silenced_for_host(&self, inputs: &NoticeInputs) -> bool {
        self.is_host_silenced || inputs.are_host_notices_off
    }

    /// Advances the stopwatches of the condition and of the harms that last.
    fn track(&mut self, inputs: &NoticeInputs) {
        let now = inputs.now_us;
        let reason = inputs.condition.filter(|reason| has_notice(*reason));
        self.condition = match (reason, self.condition) {
            (Some(reason), Some((held, since))) if reason == held => Some((held, since)),
            (Some(reason), _) => Some((reason, now)),
            (None, _) => None,
        };
        let is_slow = inputs
            .picture_delay_p50_us
            .is_some_and(|us| us >= NOTICE_DELAY_MS * 1000);
        let is_lossy = inputs.loss_fraction.is_some_and(|loss| loss >= LOSS_HARM);
        run_clock(&mut self.delay_since, is_slow, now);
        run_clock(&mut self.loss_since, is_lossy, now);
        run_clock(&mut self.degraded_since, is_degraded(inputs), now);
    }

    /// Whether a notice for the condition may be raised now: held long enough, with harm,
    /// past the grace, within the limits and not silenced.
    fn is_ready(&self, inputs: &NoticeInputs) -> bool {
        let now = inputs.now_us;
        let Some((reason, since)) = self.condition else {
            return false;
        };
        let is_past_grace = inputs
            .first_presented_us
            .is_some_and(|first| now - first >= NOTICE_GRACE);
        is_past_grace
            && now - since >= NOTICE_HOLD
            && self.has_harm(inputs)
            && !self.silenced.contains(&reason)
            && self.raised.len() < MAX_PER_SESSION
            && self
                .raised
                .last()
                .is_none_or(|&(_, at)| now - at >= MIN_GAP)
            && self
                .raised
                .iter()
                .all(|&(raised, at)| raised != reason || now - at >= REASON_GAP)
    }

    fn has_harm(&self, inputs: &NoticeInputs) -> bool {
        let now = inputs.now_us;
        let is_held = |since: Option<i64>, span: i64| since.is_some_and(|at| now - at >= span);
        let is_recovering = inputs
            .harmful_recovery_at_us
            .is_some_and(|at| at <= now && now - at <= RECOVERY_WINDOW);
        is_held(self.delay_since, NOTICE_HOLD)
            || is_held(self.loss_since, NOTICE_HOLD)
            || is_held(self.degraded_since, DEGRADED_HOLD)
            || is_recovering
            || inputs.sound_point == Some(SoundPoint::Paused)
    }
}

/// Starts the stopwatch when `is_on` first holds and clears it when it stops.
fn run_clock(since: &mut Option<i64>, is_on: bool, now: i64) {
    *since = match (is_on, *since) {
        (true, Some(at)) => Some(at),
        (true, None) => Some(now),
        (false, _) => None,
    };
}

/// In auto, the policy has cut the picture or the frame rate for a reason the viewer did
/// not ask for. Manual holds its settings, so nothing is cut.
fn is_degraded(inputs: &NoticeInputs) -> bool {
    if inputs.is_manual || inputs.last_reason == Some(QualityReason::Requested) {
        return false;
    }
    let is_small = match (inputs.capture_long_edge, inputs.fit_long_edge) {
        (Some(capture), Some(fit)) if fit > 0 => {
            u64::from(capture) * 100 <= u64::from(fit) * HARM_EDGE_PERCENT
        }
        _ => false,
    };
    is_small || inputs.fps_cap == Some(HARM_FPS_CAP)
}

/// Whether a notice is ever raised for this condition: not for `good`, `metered` or a
/// number this version does not know.
fn has_notice(reason: QualityCondition) -> bool {
    !matches!(
        reason,
        QualityCondition::Good | QualityCondition::Metered | QualityCondition::Other(_)
    )
}

/// Switch to Auto only where auto can help: not for loss or jitter (owner decision), and
/// only from manual; otherwise the quality settings.
fn action_for(reason: QualityCondition, is_manual: bool) -> NoticeAction {
    let is_helped_by_auto = !matches!(
        reason,
        QualityCondition::Lossy | QualityCondition::HighJitter
    );
    if is_manual && is_helped_by_auto {
        NoticeAction::SwitchToAuto
    } else {
        NoticeAction::OpenQualitySettings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inputs at `secs` on the paused clock: a slow connection held since the start of the
    /// session with the picture delay as the harm, the first frame presented at 0.
    fn harmed(secs: i64) -> NoticeInputs {
        NoticeInputs {
            now_us: secs * SECOND,
            first_presented_us: Some(0),
            condition: Some(QualityCondition::BandwidthLimited),
            picture_delay_p50_us: Some(200_000),
            ..NoticeInputs::default()
        }
    }

    fn notice(reason: QualityCondition, action: NoticeAction) -> Option<Option<QualityNotice>> {
        Some(Some(QualityNotice { reason, action }))
    }

    /// Ticks once a second from `from` to `to` inclusive and gives every change.
    fn run(
        machine: &mut NoticeMachine,
        from: i64,
        to: i64,
        inputs: impl Fn(i64) -> NoticeInputs,
    ) -> Vec<(i64, Option<QualityNotice>)> {
        (from..=to)
            .filter_map(|secs| machine.tick(&inputs(secs)).map(|change| (secs, change)))
            .collect()
    }

    fn raised_at(changes: Vec<(i64, Option<QualityNotice>)>) -> Vec<i64> {
        changes
            .into_iter()
            .filter(|(_, change)| change.is_some())
            .map(|(secs, _)| secs)
            .collect()
    }

    #[test]
    fn raises_once_the_condition_has_held_with_harm() {
        let mut machine = NoticeMachine::default();
        let changes = run(&mut machine, 0, 30, harmed);
        assert_eq!(
            changes[0],
            (
                10,
                Some(QualityNotice {
                    reason: QualityCondition::BandwidthLimited,
                    action: NoticeAction::OpenQualitySettings,
                })
            )
        );
    }

    #[test]
    fn nothing_inside_the_grace_of_the_first_frame() {
        let mut machine = NoticeMachine::default();
        // The condition and the harm hold from the start; only the grace is left.
        assert!(run(&mut machine, 0, 9, harmed).is_empty());
        assert_eq!(
            machine.tick(&harmed(10)),
            notice(
                QualityCondition::BandwidthLimited,
                NoticeAction::OpenQualitySettings
            )
        );
    }

    #[test]
    fn nothing_before_a_frame_was_presented() {
        let mut machine = NoticeMachine::default();
        let unpresented = |secs| NoticeInputs {
            first_presented_us: None,
            ..harmed(secs)
        };
        assert!(run(&mut machine, 0, 60, unpresented).is_empty());
    }

    #[test]
    fn nothing_without_harm() {
        let mut machine = NoticeMachine::default();
        let calm = |secs| NoticeInputs {
            picture_delay_p50_us: Some(149_000),
            loss_fraction: Some(0.029),
            ..harmed(secs)
        };
        assert!(run(&mut machine, 0, 120, calm).is_empty());
    }

    #[test]
    fn nothing_for_a_condition_without_a_notice() {
        for condition in [
            Some(QualityCondition::Good),
            Some(QualityCondition::Metered),
            Some(QualityCondition::Other(9)),
            None,
        ] {
            let mut machine = NoticeMachine::default();
            let inputs = |secs| NoticeInputs {
                condition,
                ..harmed(secs)
            };
            assert!(run(&mut machine, 0, 60, inputs).is_empty(), "{condition:?}");
        }
    }

    /// Each kind of visible harm alone raises the notice, at the earliest second it holds
    /// long enough, and not a second before.
    #[test]
    fn every_harm_raises_after_its_own_duration_and_not_before() {
        type Harm = fn(NoticeInputs) -> NoticeInputs;
        let cases: [(&str, Harm, i64); 7] = [
            (
                "delay 150 ms",
                |i| NoticeInputs {
                    picture_delay_p50_us: Some(150_000),
                    ..i
                },
                15,
            ),
            (
                "recovery in the last 10 s",
                |i| NoticeInputs {
                    harmful_recovery_at_us: Some(i.now_us - 10 * SECOND),
                    ..i
                },
                10,
            ),
            (
                "loss 3 %",
                |i| NoticeInputs {
                    loss_fraction: Some(0.03),
                    ..i
                },
                15,
            ),
            (
                "capture at 0.60 of the fit in auto",
                |i| NoticeInputs {
                    capture_long_edge: Some(1152),
                    fit_long_edge: Some(1920),
                    last_reason: Some(QualityReason::Bandwidth),
                    ..i
                },
                20,
            ),
            (
                "frame-rate cap of 15 in auto",
                |i| NoticeInputs {
                    fps_cap: Some(15),
                    last_reason: Some(QualityReason::Loss),
                    ..i
                },
                20,
            ),
            (
                "sound paused",
                |i| NoticeInputs {
                    sound_point: Some(SoundPoint::Paused),
                    ..i
                },
                10,
            ),
            ("no harm at all", |i| i, i64::MAX),
        ];
        for (name, harm, expected) in cases {
            // The harm starts at 10 s, after the grace, with the condition already held.
            let mut machine = NoticeMachine::default();
            let inputs = |secs| {
                let base = NoticeInputs {
                    picture_delay_p50_us: None,
                    ..harmed(secs)
                };
                if secs < 10 {
                    base
                } else {
                    harm(base)
                }
            };
            let first = raised_at(run(&mut machine, 0, 40, inputs))
                .first()
                .copied()
                .unwrap_or(i64::MAX);
            assert_eq!(first, expected, "{name}");
        }
    }

    #[test]
    fn harm_just_short_of_its_threshold_does_not_raise() {
        type At = fn(i64) -> NoticeInputs;
        let near_misses: [(&str, At); 6] = [
            ("delay 149 ms", |s| NoticeInputs {
                picture_delay_p50_us: Some(149_000),
                ..harmed(s)
            }),
            ("loss 2.9 %", |s| NoticeInputs {
                picture_delay_p50_us: None,
                loss_fraction: Some(0.029),
                ..harmed(s)
            }),
            ("recovery 11 s ago", |s| NoticeInputs {
                picture_delay_p50_us: None,
                harmful_recovery_at_us: Some(s * SECOND - 11 * SECOND),
                ..harmed(s)
            }),
            ("capture at 0.61 of the fit", |s| NoticeInputs {
                picture_delay_p50_us: None,
                capture_long_edge: Some(1171),
                fit_long_edge: Some(1920),
                last_reason: Some(QualityReason::Bandwidth),
                ..harmed(s)
            }),
            ("cap of 15 that was requested", |s| NoticeInputs {
                picture_delay_p50_us: None,
                fps_cap: Some(15),
                last_reason: Some(QualityReason::Requested),
                ..harmed(s)
            }),
            ("a small picture in manual", |s| NoticeInputs {
                picture_delay_p50_us: None,
                is_manual: true,
                capture_long_edge: Some(960),
                fit_long_edge: Some(1920),
                fps_cap: Some(15),
                last_reason: Some(QualityReason::Bandwidth),
                ..harmed(s)
            }),
        ];
        for (name, inputs) in near_misses {
            let mut machine = NoticeMachine::default();
            assert!(run(&mut machine, 0, 60, inputs).is_empty(), "{name}");
        }
    }

    #[test]
    fn a_harm_that_comes_and_goes_restarts_its_hold() {
        let mut machine = NoticeMachine::default();
        // Delay high from 10 s, low at 14 s, high again: the 5 s start over at 15 s.
        let flicker = |secs: i64| NoticeInputs {
            picture_delay_p50_us: Some(if secs == 14 { 10_000 } else { 200_000 }),
            ..harmed(secs)
        };
        let changes = run(&mut machine, 10, 40, flicker);
        assert_eq!(changes[0].0, 20);
    }

    #[test]
    fn a_changed_condition_restarts_the_hold() {
        let mut machine = NoticeMachine::default();
        let switching = |secs: i64| NoticeInputs {
            condition: Some(if secs < 3 {
                QualityCondition::HostBusy
            } else {
                QualityCondition::ViewerBusy
            }),
            first_presented_us: Some(-5 * SECOND),
            ..harmed(secs)
        };
        // The grace is over at 5 s; the hold of the new reason, from 3 s, is done at 8 s.
        let changes = run(&mut machine, 0, 40, switching);
        assert_eq!(
            changes[0],
            (
                8,
                Some(QualityNotice {
                    reason: QualityCondition::ViewerBusy,
                    action: NoticeAction::OpenQualitySettings,
                })
            )
        );
    }

    #[test]
    fn nothing_while_the_panel_or_the_toolbar_is_open() {
        for (panel, toolbar) in [(true, false), (false, true)] {
            let covered = |secs| NoticeInputs {
                is_panel_open: panel,
                is_toolbar_shown: toolbar,
                ..harmed(secs)
            };
            let mut machine = NoticeMachine::default();
            assert!(run(&mut machine, 0, 60, covered).is_empty());
            assert!(machine.tick(&harmed(61)).is_some(), "raised once uncovered");
        }
    }

    #[test]
    fn a_shown_notice_is_withdrawn_when_the_panel_or_the_toolbar_opens() {
        for (panel, toolbar) in [(true, false), (false, true)] {
            let covered = |secs| NoticeInputs {
                is_panel_open: panel,
                is_toolbar_shown: toolbar,
                ..harmed(secs)
            };
            let mut machine = NoticeMachine::default();
            assert_eq!(run(&mut machine, 0, 10, harmed).len(), 1);
            assert_eq!(machine.tick(&covered(11)), Some(None));
            assert_eq!(machine.tick(&covered(12)), None);
        }
    }

    #[test]
    fn nothing_once_notices_for_the_host_are_off() {
        let mut machine = NoticeMachine::default();
        let off = |secs| NoticeInputs {
            are_host_notices_off: true,
            ..harmed(secs)
        };
        assert!(run(&mut machine, 0, 60, off).is_empty());
    }

    #[test]
    fn a_session_dismissal_silences_that_reason_only() {
        let mut machine = NoticeMachine::default();
        assert_eq!(run(&mut machine, 0, 10, harmed).len(), 1);
        machine.dismiss(NoticeScope::Session);
        // The same reason stays silent for good, however long it holds.
        assert!(run(&mut machine, 11, 2000, harmed).is_empty());
        // Another reason, past the minimum gap, is still raised.
        let other = |secs| NoticeInputs {
            condition: Some(QualityCondition::HostBusy),
            ..harmed(secs)
        };
        assert_eq!(raised_at(run(&mut machine, 2001, 2020, other)).len(), 1);
    }

    #[test]
    fn a_host_dismissal_silences_every_reason() {
        let mut machine = NoticeMachine::default();
        assert_eq!(run(&mut machine, 0, 10, harmed).len(), 1);
        machine.dismiss(NoticeScope::Host);
        let other = |secs| NoticeInputs {
            condition: Some(QualityCondition::HostBusy),
            ..harmed(secs)
        };
        assert!(run(&mut machine, 11, 5000, other).is_empty());
    }

    #[test]
    fn a_dismissal_with_nothing_shown_silences_nothing() {
        let mut machine = NoticeMachine::default();
        machine.dismiss(NoticeScope::Session);
        machine.dismiss(NoticeScope::Host);
        assert_eq!(raised_at(run(&mut machine, 0, 30, harmed)).len(), 1);
    }

    #[test]
    fn a_notice_is_withdrawn_after_eight_seconds_and_not_raised_again_soon() {
        let mut machine = NoticeMachine::default();
        let changes = run(&mut machine, 0, 400, harmed);
        assert_eq!(changes.len(), 4, "{changes:?}");
        assert_eq!(changes[0].0, 10);
        assert_eq!(changes[1], (18, None));
        // The same reason again only after 5 minutes from the first.
        assert_eq!(changes[2].0, 310);
        assert_eq!(changes[3], (318, None));
    }

    #[test]
    fn a_notice_is_withdrawn_when_its_condition_ends() {
        let mut machine = NoticeMachine::default();
        assert_eq!(run(&mut machine, 0, 10, harmed).len(), 1);
        let ended = NoticeInputs {
            condition: Some(QualityCondition::Good),
            ..harmed(12)
        };
        assert_eq!(machine.tick(&ended), Some(None));
        let unknown = NoticeInputs {
            condition: None,
            ..harmed(13)
        };
        assert_eq!(machine.tick(&unknown), None);
    }

    #[test]
    fn at_most_three_in_a_session() {
        let reasons = [
            QualityCondition::BandwidthLimited,
            QualityCondition::HostBusy,
            QualityCondition::ViewerBusy,
            QualityCondition::Lossy,
            QualityCondition::HighJitter,
        ];
        let mut machine = NoticeMachine::default();
        let inputs = |secs: i64| NoticeInputs {
            condition: Some(reasons[((secs / 100) as usize).min(reasons.len() - 1)]),
            ..harmed(secs)
        };
        // Each reason holds 100 s; raised after its 5 s hold (the first after the grace).
        assert_eq!(
            raised_at(run(&mut machine, 0, 600, inputs)),
            vec![10, 105, 205]
        );
    }

    #[test]
    fn a_second_notice_waits_out_the_sixty_seconds() {
        let reasons = [
            QualityCondition::BandwidthLimited,
            QualityCondition::HostBusy,
        ];
        let mut machine = NoticeMachine::default();
        // The second reason's hold is done at 25 s, but the first was raised at 10 s.
        let inputs = |secs: i64| NoticeInputs {
            condition: Some(reasons[usize::from(secs >= 20)]),
            ..harmed(secs)
        };
        assert_eq!(raised_at(run(&mut machine, 0, 100, inputs)), vec![10, 70]);
    }

    #[test]
    fn the_action_follows_the_reason_and_the_mode() {
        use NoticeAction::{OpenQualitySettings as Open, SwitchToAuto as Auto};
        let table = [
            (QualityCondition::BandwidthLimited, Auto, Open),
            (QualityCondition::Lossy, Open, Open),
            (QualityCondition::HighJitter, Open, Open),
            (QualityCondition::Relayed, Auto, Open),
            (QualityCondition::HostBusy, Auto, Open),
            (QualityCondition::ViewerBusy, Auto, Open),
        ];
        for (reason, in_manual, in_auto) in table {
            for (is_manual, expected) in [(true, in_manual), (false, in_auto)] {
                let mut machine = NoticeMachine::default();
                let inputs = |secs| NoticeInputs {
                    condition: Some(reason),
                    is_manual,
                    ..harmed(secs)
                };
                let changes = run(&mut machine, 0, 10, inputs);
                assert_eq!(
                    changes,
                    vec![(
                        10,
                        Some(QualityNotice {
                            reason,
                            action: expected
                        })
                    )],
                    "{reason:?} manual={is_manual}"
                );
            }
        }
    }

    #[test]
    fn a_dismissal_then_a_withdrawal_leaves_it_silenced() {
        // Dismissed, then the condition ends and returns: still silent.
        let mut machine = NoticeMachine::default();
        assert_eq!(run(&mut machine, 0, 10, harmed).len(), 1);
        machine.dismiss(NoticeScope::Session);
        let ended = NoticeInputs {
            condition: Some(QualityCondition::Good),
            ..harmed(11)
        };
        assert_eq!(machine.tick(&ended), None);
        assert!(run(&mut machine, 12, 1000, harmed).is_empty());
    }
}
