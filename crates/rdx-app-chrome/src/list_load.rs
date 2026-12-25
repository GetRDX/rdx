//! What the computer list draws while a pass is in flight.
//!
//! A pass that answers inside the wait is drawn at once. One that answers after the skeleton
//! is up stays behind it until the skeleton has been up for the same wait, then the two trade
//! places. With animations on, that trade takes [`FADE_MS`]. With them off, it takes none.
//! While the bars are up they share one pulse ([`crate::skeleton`]). A wait that runs for
//! [`STILL_MS`] says "Still loading…" with Retry. A read the directory says failed before any
//! pass read the list ends the wait at once, at any point of it: the failure line and a Retry
//! link, and no pulse; a pass that follows draws its rows at once. A failed read leaves rows
//! that are up as they are. The first live pass is announced once. Nothing here waits, and
//! nothing here reads the wall clock.

use rdx_words::app_shell;

use crate::hold::HOLD_MS;
use crate::home::{flat, HomeSection};
use crate::skeleton;

/// How long the skeleton and the rows take to trade places, when animations are on.
pub const FADE_MS: u64 = 150;

/// How long a wait runs before the skeleton gives way to a sentence and Retry.
pub const STILL_MS: u64 = 10_000;

/// What the list shows at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// The wait has not reached the skeleton. Keep the rows' height and draw nothing there.
    Holding,
    /// Draw the skeleton.
    Skeleton,
    /// The wait has run for [`STILL_MS`]. Draw the sentence and Retry, not the bars.
    StillLoading,
    /// Draw the rows. `updating` is the quiet note while a newer pass has not answered.
    Rows { updating: bool },
    /// The directory could not start.
    Unavailable,
    /// No pass has read the list, and the latest could not. Draw the failure line and a
    /// Retry link, a dash in the counts, and no pulse.
    Failed,
}

/// What Retry does with the list that is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListRetry {
    /// The directory never started.
    Restart,
    /// Rows are on screen. Keep them and read again.
    Keep,
    /// No rows yet. The skeleton waits again.
    Cold,
}

#[derive(Clone)]
enum State {
    Cold {
        started: u64,
        shown_at: Option<u64>,
    },
    Answered {
        sections: Vec<HomeSection>,
        updating: bool,
        /// The skeleton stays fully up until this moment, then fades for `fade_ms`.
        skeleton_until: Option<u64>,
        fade_ms: u64,
        /// The long sentence follows [`STILL_MS`] from here, while the rows stay.
        update_since: Option<u64>,
    },
    Unavailable,
    Failed,
}

/// The list's wait, its rows, and the one announcement of a live pass.
#[derive(Clone)]
pub struct ListLoad {
    animations: bool,
    told: bool,
    pending: Option<String>,
    state: State,
}

impl ListLoad {
    /// A directory that has started and has nothing to show yet. `now` is the window's clock
    /// when the wait began.
    pub fn waiting(animations: bool, now: u64) -> Self {
        Self {
            animations,
            told: false,
            pending: None,
            state: State::Cold {
                started: now,
                shown_at: None,
            },
        }
    }

    /// The directory could not start.
    pub fn unavailable() -> Self {
        Self {
            animations: true,
            told: false,
            pending: None,
            state: State::Unavailable,
        }
    }

    /// Animations went on or off. Off ends a fade on the next read.
    pub fn set_animations(&mut self, on: bool) {
        self.animations = on;
        if !on {
            if let State::Answered { fade_ms, .. } = &mut self.state {
                *fade_ms = 0;
            }
        }
    }

    /// A live pass answered. The first one is announced once the rows are what is drawn.
    pub fn arrived(&mut self, sections: Vec<HomeSection>, now: u64) {
        self.note_shown(now);
        let (skeleton_until, fade_ms) = match &self.state {
            State::Cold { shown_at, .. } => match shown_at {
                Some(shown) => {
                    let hold_end = shown.saturating_add(HOLD_MS);
                    let until = if now < hold_end { hold_end } else { now };
                    let fade_ms = if self.animations { FADE_MS } else { 0 };
                    (Some(until), fade_ms)
                }
                None => (None, 0),
            },
            State::Answered { .. } | State::Unavailable | State::Failed => (None, 0),
        };
        let count = flat(&sections).len();
        if !self.told {
            self.pending = Some(app_shell::computers_found(count));
            self.told = true;
        }
        self.state = State::Answered {
            sections,
            updating: false,
            skeleton_until,
            fade_ms,
            update_since: None,
        };
    }

    /// The directory says the list's read failed before any pass read it. A wait, also one
    /// that already says "Still loading…", turns to the failure. Rows that are up stay.
    pub fn failed(&mut self) {
        if matches!(self.state, State::Cold { .. }) {
            self.state = State::Failed;
        }
    }

    /// Retry after the long wait. The skeleton waits again, and the count is still said once
    /// when a pass answers.
    pub fn retry(&mut self, now: u64) {
        self.pending = None;
        self.state = State::Cold {
            started: now,
            shown_at: None,
        };
    }

    /// What Retry does with the list that is showing.
    pub fn retry_plan(&self) -> ListRetry {
        match &self.state {
            State::Unavailable => ListRetry::Restart,
            State::Answered { .. } => ListRetry::Keep,
            State::Cold { .. } | State::Failed => ListRetry::Cold,
        }
    }

    /// A newer pass over rows that are already up. The rows stay, and the long sentence
    /// waits another [`STILL_MS`] from `now`.
    pub fn reread(&mut self, now: u64) {
        if let State::Answered {
            updating,
            update_since,
            ..
        } = &mut self.state
        {
            *updating = true;
            *update_since = Some(now);
        }
    }

    /// What to draw at `now`.
    pub fn face(&mut self, now: u64) -> Face {
        self.note_shown(now);
        self.face_at(now)
    }

    /// How opaque the skeleton bars are, 0 to 255. Zero draws no bars.
    /// `pulse_ms` is how long the window's pulse has been running, 0 on its first frame.
    pub fn skeleton_opacity(&mut self, now: u64, pulse_ms: u64) -> u8 {
        self.note_shown(now);
        let present = self.presence(now);
        if present == 0 {
            return 0;
        }
        skeleton::compose(pulse_ms, self.animations, present)
    }

    pub fn pulses(&self, now: u64) -> bool {
        self.animations
            && (self.presence(now) > 0
                || matches!(self.face_at(now), Face::Skeleton | Face::StillLoading))
    }

    pub fn sections(&self) -> &[HomeSection] {
        match &self.state {
            State::Answered { sections, .. } => sections,
            State::Cold { .. } | State::Unavailable | State::Failed => &[],
        }
    }

    /// The announcement, once the rows are what is drawn. None while the skeleton is up,
    /// and none again after it was taken.
    pub fn take_announcement(&mut self, now: u64) -> Option<String> {
        if !matches!(self.face(now), Face::Rows { .. }) {
            return None;
        }
        self.pending.take()
    }

    /// When the picture next changes, in milliseconds. A moving pulse is not one of these
    /// changes: the bars keep their place and only their opacity moves. None when only a new
    /// pass would change the picture.
    pub fn wake_in(&mut self, now: u64) -> Option<u64> {
        self.note_shown(now);
        let boundary = match &self.state {
            State::Cold { started, .. } => {
                let elapsed = now.saturating_sub(*started);
                if elapsed < HOLD_MS {
                    Some(HOLD_MS - elapsed)
                } else if elapsed < STILL_MS {
                    Some(STILL_MS - elapsed)
                } else {
                    None
                }
            }
            State::Answered {
                skeleton_until,
                fade_ms,
                updating,
                update_since,
                ..
            } => {
                let fade = skeleton_until.and_then(|until| {
                    if now < until {
                        Some(until - now)
                    } else {
                        let end = until.saturating_add(*fade_ms);
                        if *fade_ms == 0 || now >= end {
                            None
                        } else {
                            Some(end - now)
                        }
                    }
                });
                let refresh = if *updating {
                    update_since.and_then(|since| {
                        let elapsed = now.saturating_sub(since);
                        (elapsed < STILL_MS).then(|| STILL_MS - elapsed)
                    })
                } else {
                    None
                };
                match (fade, refresh) {
                    (Some(fade), Some(refresh)) => Some(fade.min(refresh)),
                    (Some(ms), None) | (None, Some(ms)) => Some(ms),
                    (None, None) => None,
                }
            }
            State::Unavailable | State::Failed => None,
        };
        boundary.map(|ms| ms.max(1))
    }

    pub fn motion(&mut self, now: u64) -> u8 {
        self.note_shown(now);
        self.presence(now)
    }

    /// How fully the skeleton still occupies its place, before the pulse. 255 is solid,
    /// and the fade counts down to 0.
    fn presence(&self, now: u64) -> u8 {
        match &self.state {
            State::Cold { .. } => match self.face_at(now) {
                Face::Skeleton => 255,
                Face::Holding
                | Face::StillLoading
                | Face::Rows { .. }
                | Face::Unavailable
                | Face::Failed => 0,
            },
            State::Answered {
                skeleton_until,
                fade_ms,
                ..
            } => {
                let Some(until) = *skeleton_until else {
                    return 0;
                };
                if now < until {
                    return 255;
                }
                if *fade_ms == 0 || now >= until.saturating_add(*fade_ms) {
                    return 0;
                }
                let gone = (255 * now.saturating_sub(until)) / *fade_ms;
                255 - u8::try_from(gone).unwrap_or(255)
            }
            State::Unavailable | State::Failed => 0,
        }
    }

    fn face_at(&self, now: u64) -> Face {
        match &self.state {
            State::Unavailable => Face::Unavailable,
            State::Failed => Face::Failed,
            State::Cold { started, .. } => {
                let elapsed = now.saturating_sub(*started);
                if elapsed >= STILL_MS {
                    Face::StillLoading
                } else if elapsed >= HOLD_MS {
                    Face::Skeleton
                } else {
                    Face::Holding
                }
            }
            State::Answered {
                updating,
                skeleton_until,
                ..
            } => {
                if skeleton_until.is_some_and(|until| now < until) {
                    Face::Skeleton
                } else {
                    Face::Rows {
                        updating: *updating,
                    }
                }
            }
        }
    }

    /// The skeleton counts as shown the first time it is looked at after the wait.
    fn note_shown(&mut self, now: u64) {
        if let State::Cold { started, shown_at } = &mut self.state {
            if shown_at.is_none() && now.saturating_sub(*started) >= HOLD_MS {
                *shown_at = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::flat;
    use rdx_viewer_core::facade::{DeviceGlyph, DeviceGroup, DeviceRow, DeviceStatus, Target};

    fn studio() -> DeviceRow {
        DeviceRow {
            id: "live-1".to_owned(),
            group: DeviceGroup::Tailscale,
            name: "Studio".to_owned(),
            glyph: DeviceGlyph::Windows,
            status: DeviceStatus::Available,
            status_label: "Available".to_owned(),
            route: Some("direct".to_owned()),
            note: None,
            addresses: vec!["192.0.2.1".to_owned()],
            target: Some(Target::Tailscale {
                device: "studio".to_owned(),
            }),
            can_pair: true,
            refusal: None,
        }
    }

    fn three() -> Vec<HomeSection> {
        let mut rows = Vec::new();
        for index in 0..3 {
            let mut row = studio();
            row.id = format!("live-{index}");
            row.name = format!("Studio {index}");
            rows.push(row);
        }
        vec![HomeSection {
            group: DeviceGroup::Tailscale,
            notices: Vec::new(),
            rows,
        }]
    }

    #[test]
    fn the_first_skeleton_frame_is_fully_opaque() {
        let mut load = ListLoad::waiting(true, 0);
        assert_eq!(load.face(HOLD_MS), Face::Skeleton);
        assert_ne!(skeleton::factor(HOLD_MS, true), 255);
        assert_eq!(load.skeleton_opacity(HOLD_MS, 0), 255);
    }

    #[test]
    fn a_wait_shows_the_skeleton_then_the_long_sentence() {
        let mut load = ListLoad::waiting(true, 0);
        assert_eq!(load.face(0), Face::Holding);
        assert_eq!(load.skeleton_opacity(0, 0), 0);
        assert_eq!(load.wake_in(0), Some(HOLD_MS));
        assert_eq!(load.face(HOLD_MS - 1), Face::Holding);
        assert_eq!(load.face(HOLD_MS), Face::Skeleton);
        assert_eq!(load.skeleton_opacity(HOLD_MS, 0), 255);
        assert_eq!(load.face(STILL_MS - 1), Face::Skeleton);
        assert_eq!(load.wake_in(HOLD_MS), Some(STILL_MS - HOLD_MS));
        assert!(load.pulses(HOLD_MS));
        assert_eq!(
            load.skeleton_opacity(HOLD_MS + 750, 750),
            skeleton::factor(750, true)
        );
        assert_eq!(load.face(STILL_MS), Face::StillLoading);
        assert_eq!(load.skeleton_opacity(STILL_MS, 0), 0);
        assert_eq!(load.wake_in(STILL_MS), None);
        assert!(load.pulses(STILL_MS));
        load.retry(STILL_MS);
        assert_eq!(load.face(STILL_MS), Face::Holding);
        assert!(!load.pulses(STILL_MS));
        assert_eq!(load.face(STILL_MS + HOLD_MS), Face::Skeleton);
        assert_eq!(load.skeleton_opacity(STILL_MS + HOLD_MS, 0), 255);
        assert_eq!(load.take_announcement(STILL_MS + HOLD_MS), None);
    }

    #[test]
    fn an_answer_inside_the_wait_is_the_rows_and_is_said_once() {
        let mut load = ListLoad::waiting(true, 0);
        assert_eq!(load.face(0), Face::Holding);
        load.arrived(three(), 100);
        assert_eq!(load.face(100), Face::Rows { updating: false });
        assert_eq!(load.skeleton_opacity(100, 0), 0);
        assert_eq!(load.take_announcement(100).as_deref(), Some("3 computers"));
        load.arrived(three(), 200);
        assert_eq!(load.take_announcement(200), None);
        assert_eq!(load.wake_in(200), None);
    }

    #[test]
    fn a_shown_skeleton_stays_then_fades_unless_animations_are_off() {
        let mut fading = ListLoad::waiting(true, 0);
        assert_eq!(fading.face(HOLD_MS), Face::Skeleton);
        fading.arrived(three(), HOLD_MS);
        assert_eq!(fading.face(HOLD_MS), Face::Skeleton);
        assert_eq!(fading.take_announcement(HOLD_MS), None);
        assert_eq!(fading.face(HOLD_MS + HOLD_MS - 1), Face::Skeleton);
        assert_eq!(
            fading.face(HOLD_MS + HOLD_MS),
            Face::Rows { updating: false }
        );
        assert_eq!(fading.skeleton_opacity(HOLD_MS + HOLD_MS, 0), 255);
        assert_eq!(
            fading.take_announcement(HOLD_MS + HOLD_MS).as_deref(),
            Some("3 computers")
        );
        let mid = HOLD_MS + HOLD_MS + 75;
        assert_eq!(fading.skeleton_opacity(mid, 0), 128);
        assert_eq!(fading.wake_in(HOLD_MS + HOLD_MS), Some(FADE_MS));
        assert!(fading.pulses(mid));
        let end = HOLD_MS + HOLD_MS + FADE_MS;
        assert_eq!(fading.skeleton_opacity(end, 0), 0);
        assert_eq!(fading.wake_in(end), None);

        let mut still = ListLoad::waiting(false, 0);
        assert_eq!(still.face(HOLD_MS), Face::Skeleton);
        assert_eq!(still.skeleton_opacity(HOLD_MS, 0), 204);
        assert_eq!(still.skeleton_opacity(HOLD_MS + 750, 750), 204);
        assert!(!still.pulses(HOLD_MS));
        assert_eq!(still.wake_in(HOLD_MS), Some(STILL_MS - HOLD_MS));
        still.arrived(three(), HOLD_MS + 100);
        assert_eq!(still.face(HOLD_MS + HOLD_MS - 1), Face::Skeleton);
        assert_eq!(
            still.face(HOLD_MS + HOLD_MS),
            Face::Rows { updating: false }
        );
        assert_eq!(still.skeleton_opacity(HOLD_MS + HOLD_MS, 0), 0);
    }

    #[test]
    fn a_wait_begun_after_the_window_opened_holds_before_still_loading() {
        let mut load = ListLoad::waiting(true, 20_000);
        assert_eq!(load.face(20_000), Face::Holding);
        assert_eq!(load.face(20_000 + HOLD_MS), Face::Skeleton);
        assert_eq!(load.face(20_000 + STILL_MS - 1), Face::Skeleton);
        assert_eq!(load.face(20_000 + STILL_MS), Face::StillLoading);
    }

    /// A pass that answers with no computers ends the wait, even one already saying "Still loading…".
    #[test]
    fn a_pass_with_no_computers_ends_a_wait_that_was_still_loading() {
        let mut load = ListLoad::waiting(false, 0);
        assert_eq!(load.face(HOLD_MS), Face::Skeleton);
        assert_eq!(load.face(STILL_MS), Face::StillLoading);
        load.arrived(Vec::new(), STILL_MS + 1);
        assert_eq!(load.face(STILL_MS + 1), Face::Rows { updating: false });
        assert!(crate::home::shows_empty_computers(load.sections(), ""));
        assert_eq!(
            load.take_announcement(STILL_MS + 1).as_deref(),
            Some("0 computers")
        );
        assert_eq!(load.wake_in(STILL_MS + 1), None);
    }

    /// A read that fails ends the wait, whether the bars were up or it already said "Still
    /// loading…": the pulse stops and nothing more is scheduled.
    #[test]
    fn a_failed_read_ends_the_wait_with_no_pulse() {
        for (at, waiting) in [(HOLD_MS, Face::Skeleton), (STILL_MS, Face::StillLoading)] {
            let mut load = ListLoad::waiting(true, 0);
            assert_eq!(load.face(at), waiting);
            assert!(load.pulses(at), "{waiting:?}");
            load.failed();
            assert_eq!(load.face(at), Face::Failed, "{waiting:?}");
            assert!(!load.pulses(at), "{waiting:?}");
            assert_eq!(load.skeleton_opacity(at, 0), 0, "{waiting:?}");
            assert_eq!(load.wake_in(at), None, "{waiting:?}");
        }
    }

    /// Retry after a failed read waits again from the click, with the bars and their pulse.
    #[test]
    fn retry_after_a_failed_read_waits_again_from_the_click() {
        let mut load = ListLoad::waiting(true, 0);
        load.failed();
        assert_eq!(load.retry_plan(), ListRetry::Cold);
        load.retry(1_000);
        assert_eq!(load.face(1_000), Face::Holding);
        let shown = 1_000 + HOLD_MS;
        assert_eq!(load.face(shown), Face::Skeleton);
        assert!(load.pulses(shown));
    }

    /// A pass after a failed read draws its rows at once: the bars were not on screen, so
    /// nothing holds or fades them. Its count is said once.
    #[test]
    fn a_pass_after_a_failed_read_draws_its_rows_at_once() {
        let mut load = ListLoad::waiting(true, 0);
        assert_eq!(load.face(HOLD_MS), Face::Skeleton);
        load.failed();
        load.arrived(three(), 2_000);
        assert_eq!(load.face(2_000), Face::Rows { updating: false });
        assert_eq!(load.wake_in(2_000), None);
        assert_eq!(
            load.take_announcement(2_000).as_deref(),
            Some("3 computers")
        );
        assert_eq!(load.take_announcement(2_000), None);
    }

    /// A failed read while rows are up leaves them: the list keeps what it showed.
    #[test]
    fn a_failed_read_over_rows_that_are_up_changes_nothing() {
        let mut load = ListLoad::waiting(true, 0);
        load.arrived(three(), 0);
        load.reread(0);
        load.failed();
        assert_eq!(load.face(0), Face::Rows { updating: true });
        assert_eq!(load.retry_plan(), ListRetry::Keep);
        assert_eq!(flat(load.sections()).len(), 3);
    }

    #[test]
    fn rows_updating_past_ten_seconds_do_not_overflow_their_wake() {
        let mut load = ListLoad::waiting(true, 0);
        load.arrived(three(), 0);
        load.reread(0);
        assert_eq!(load.face(STILL_MS + 1), Face::Rows { updating: true });
        assert_eq!(load.wake_in(STILL_MS + 1), None);
    }

    #[test]
    fn retry_over_rows_that_are_up_keeps_them_and_an_unavailable_list_restarts() {
        let mut saved = ListLoad::waiting(true, 0);
        saved.arrived(three(), 0);
        assert_eq!(saved.retry_plan(), ListRetry::Keep);
        saved.reread(40);
        assert_eq!(saved.face(40), Face::Rows { updating: true });
        assert_eq!(flat(saved.sections()).len(), 3);

        let cold = ListLoad::waiting(true, 0);
        assert_eq!(cold.retry_plan(), ListRetry::Cold);
        let mut cold = cold;
        cold.retry(5);
        assert!(cold.sections().is_empty());
        assert_eq!(cold.face(5), Face::Holding);

        let unavailable = ListLoad::unavailable();
        assert_eq!(unavailable.retry_plan(), ListRetry::Restart);
    }
}
