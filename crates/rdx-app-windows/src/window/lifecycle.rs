//! The order in which a window's session and presenter are let go, and how a window opens.

/// Whether a window goes fullscreen as its session presents: when the person's setting says
/// that a new desktop session opens fullscreen, and only at the window's first picture, so a
/// window the person took out of fullscreen stays so through Try Again. One application's
/// window has no fullscreen, whatever the setting says.
pub fn opens_fullscreen(
    setting_is_fullscreen: bool,
    is_app_stream: bool,
    is_first_picture: bool,
) -> bool {
    setting_is_fullscreen && !is_app_stream && is_first_picture
}

/// What a window holds when it is taken down. A set-up that failed half way holds less.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parts {
    pub has_presenter: bool,
    /// The session's handle for the frame sink (`presenter_port`), attached or not.
    pub has_port: bool,
    /// The window was destroyed while the presenter still stood.
    pub is_window_gone: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// `rdx_presenter_windows_display_lost`.
    DisplayLost,
    /// `rdx_presenter_windows_close`. It waits for the presenter's threads, for up to about
    /// four seconds, so nothing is borrowed or locked across it.
    ClosePresenter,
    /// `rdx_viewer_session_detach_frame_sink`.
    DetachSink,
    /// `rdx_presenter_windows_destroy`.
    DestroyPresenter,
    /// `rdx_viewer_session_release_presenter_port`.
    ReleasePort,
}

/// The steps that let go of what the window holds, in the order the frame sink's header
/// gives: the presenter is closed first, so that no sink call waits for the window thread;
/// then the sink is detached, which waits for a call that is running; only then is the
/// presenter freed; and the session's handle goes last. The handle is detached even when
/// nothing was attached through it, because only a detached handle can be released.
pub fn teardown(parts: Parts) -> Vec<Step> {
    let presenter = |step| parts.has_presenter.then_some(step);
    let port = |step| parts.has_port.then_some(step);
    [
        presenter(Step::DisplayLost).filter(|_| parts.is_window_gone),
        presenter(Step::ClosePresenter),
        port(Step::DetachSink),
        presenter(Step::DestroyPresenter),
        port(Step::ReleasePort),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// How long closing waits for the core to say that the session is over.
pub const CLOSE_BOUND_MS: u64 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseStep {
    /// Give input up and call the session's `close`.
    EndSession,
    /// Take the presenter down and destroy the window. `is_timed_out` when the core did
    /// not report the session's end within the bound.
    Finish { is_timed_out: bool },
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Open,
    Waiting {
        deadline_ms: u64,
    },
    Finished,
}

/// The window's way from a request to close to its end.
#[derive(Default)]
pub struct Closing {
    phase: Phase,
}

impl Closing {
    /// The person asked for the window to close. `is_over` says that the session failed or
    /// ended already.
    pub fn request(&mut self, now_ms: u64, has_session: bool, is_over: bool) -> Vec<CloseStep> {
        if self.phase != Phase::Open {
            return Vec::new();
        }
        let finish = CloseStep::Finish {
            is_timed_out: false,
        };
        if !has_session {
            self.phase = Phase::Finished;
            return vec![finish];
        }
        if is_over {
            self.phase = Phase::Finished;
            return vec![CloseStep::EndSession, finish];
        }
        self.phase = Phase::Waiting {
            deadline_ms: now_ms + CLOSE_BOUND_MS,
        };
        vec![CloseStep::EndSession]
    }

    /// The core reported that the session failed or ended. A window that was not asked to
    /// close stays, to say why.
    pub fn session_over(&mut self) -> Option<CloseStep> {
        if !matches!(self.phase, Phase::Waiting { .. }) {
            return None;
        }
        self.phase = Phase::Finished;
        Some(CloseStep::Finish {
            is_timed_out: false,
        })
    }

    pub fn tick(&mut self, now_ms: u64) -> Option<CloseStep> {
        match self.phase {
            Phase::Waiting { deadline_ms } if now_ms >= deadline_ms => {
                self.phase = Phase::Finished;
                Some(CloseStep::Finish { is_timed_out: true })
            }
            _ => None,
        }
    }

    pub fn is_closing(&self) -> bool {
        self.phase != Phase::Open
    }

    pub fn is_waiting(&self) -> bool {
        matches!(self.phase, Phase::Waiting { .. })
    }
}
