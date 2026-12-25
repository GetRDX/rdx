//! What a change of the window's display asks of the presenter, and how a lost graphics
//! device is asked for again.

/// A change of the display the window is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayEvent {
    /// The window's scale changed (`WM_DPICHANGED`).
    DpiChanged,
    /// The window is on another monitor.
    MonitorChanged,
    /// The displays themselves changed (`WM_DISPLAYCHANGE`): a resolution, or which exist.
    DisplayReconfigured,
}

/// The `moved` that `rdx_presenter_windows_display_changed` is given for an event: whether
/// another adapter may drive the window now.
pub fn is_moved(event: DisplayEvent) -> bool {
    match event {
        DisplayEvent::DpiChanged => false,
        DisplayEvent::MonitorChanged | DisplayEvent::DisplayReconfigured => true,
    }
}

/// Follows which monitor the window is on.
#[derive(Default)]
pub struct MonitorTrack {
    monitor: Option<isize>,
}

impl MonitorTrack {
    /// The window is on `monitor`. True when it was on another one before.
    pub fn seen(&mut self, monitor: isize) -> bool {
        let before = self.monitor.replace(monitor);
        before.is_some_and(|before| before != monitor)
    }
}

/// After each time the presenter was asked for a device again: how long to wait for a
/// frame to show before asking once more, and after the last, before giving up.
pub const RETRY_AFTER_MS: [u64; 5] = [500, 1000, 2000, 4000, 4000];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryStep {
    /// Call `rdx_presenter_windows_display_changed(presenter, 1)`.
    AskAgain,
    /// A frame showed: the device works.
    Recovered,
    /// Asked as often as the bound allows, and no frame showed.
    GaveUp,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Working,
    /// Asked `asked` times; the next step is due at `due_ms`.
    Retrying {
        asked: usize,
        due_ms: u64,
    },
    GaveUp,
}

/// The bounded retry after the presenter's `device_lost`.
///
/// `rdx_presenter_windows_display_changed` returns nothing: a display that has no device to
/// give leaves the presenter dark without a word, and one that gives the lost device again
/// never draws. So the only sign that asking worked is a frame presented afterwards, and
/// the shell asks again while none is, [`RETRY_AFTER_MS`] apart. Asking a presenter whose
/// device works is harmless: it is answered with the same device.
#[derive(Default)]
pub struct DeviceRecovery {
    phase: Phase,
    /// The presented count when the device was lost, or when the shell gave up.
    presented: u64,
}

impl DeviceRecovery {
    /// The presenter said its device is lost. A loss while retrying does not start the
    /// count again, so the bound holds for a device that is lost each time it is made.
    pub fn lost(&mut self, now_ms: u64, presented: u64) {
        if matches!(self.phase, Phase::Retrying { .. }) {
            return;
        }
        self.phase = Phase::Retrying {
            asked: 0,
            due_ms: now_ms,
        };
        self.presented = presented;
    }

    /// What to do at `now_ms`, with the presenter's count of presented frames.
    pub fn tick(&mut self, now_ms: u64, presented: u64) -> Option<RecoveryStep> {
        match self.phase {
            Phase::Working => None,
            _ if presented > self.presented => {
                self.phase = Phase::Working;
                Some(RecoveryStep::Recovered)
            }
            Phase::GaveUp => None,
            Phase::Retrying { due_ms, .. } if now_ms < due_ms => None,
            Phase::Retrying { asked, .. } if asked == RETRY_AFTER_MS.len() => {
                self.phase = Phase::GaveUp;
                Some(RecoveryStep::GaveUp)
            }
            Phase::Retrying { asked, .. } => {
                self.phase = Phase::Retrying {
                    asked: asked + 1,
                    due_ms: now_ms + RETRY_AFTER_MS[asked],
                };
                Some(RecoveryStep::AskAgain)
            }
        }
    }

    pub fn is_retrying(&self) -> bool {
        matches!(self.phase, Phase::Retrying { .. })
    }

    pub fn has_given_up(&self) -> bool {
        self.phase == Phase::GaveUp
    }

    /// Whether [`Self::tick`] still has something to wait for.
    pub fn is_watching(&self) -> bool {
        self.phase != Phase::Working
    }
}
