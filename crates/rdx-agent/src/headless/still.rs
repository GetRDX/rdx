//! Native screenshots: the core's `still_for`, waited for by the driver's call. The core
//! keeps the bytes until the host's last one and checks each image before its sink hears of
//! it, so what arrives here is whole PNGs of the sizes the host declared.

use std::num::NonZeroU64;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdx_viewer_core::facade::{
    DisplayAvailability, DisplayList, Still as CoreStill, StillError, StillReason, StillSink,
    StillTarget as CoreTarget, ViewerSession, STILL_DEADLINE,
};

use crate::driver::{DriverError, DriverErrorKind, Still, StillTarget, Stills, NO_NATIVE_STILLS};

/// How long past the core's own deadline the call waits before it cancels the still itself.
/// The core ends a still at [`STILL_DEADLINE`] and says so; this only covers a core that
/// does not.
const BACKSTOP: Duration = Duration::from_secs(5);

/// Hands the still's one outcome to the call that waits for it.
struct Outcome(Sender<Result<Vec<CoreStill>, StillError>>);

impl StillSink for Outcome {
    fn outcome(&self, outcome: Result<Vec<CoreStill>, StillError>) {
        // The call stopped waiting when its receiver is gone.
        let _ = self.0.send(outcome);
    }
}

/// The host's pixels of `requested`, from the call to the host's last byte.
pub(super) fn take(
    session: &ViewerSession,
    operation: NonZeroU64,
    requested: StillTarget,
) -> Result<Stills, DriverError> {
    if !session.has_stills() {
        return Err(unavailable());
    }
    let target = core_target(
        requested,
        session.app_stream_id().is_some(),
        &session.displays(),
    )?;
    let (sender, receiver) = mpsc::channel();
    let started = Instant::now();
    session.still_for(operation, target, Arc::new(Outcome(sender)));
    let heard = heard(&receiver, STILL_DEADLINE + BACKSTOP);
    if heard == Err(StillError::TimedOut) {
        // A still the core already ended is not changed by this.
        session.still_cancel_for(operation);
    }
    let images = heard.map_err(outcome_error)?;
    Ok(Stills {
        images: images.into_iter().map(driver_still).collect(),
        elapsed: started.elapsed(),
    })
}

/// What the core told the sink within `wait`. A sink let go of unheard means the session
/// ended, which the core says by itself; this covers a core that drops it.
fn heard(
    receiver: &Receiver<Result<Vec<CoreStill>, StillError>>,
    wait: Duration,
) -> Result<Vec<CoreStill>, StillError> {
    match receiver.recv_timeout(wait) {
        Ok(outcome) => outcome,
        Err(RecvTimeoutError::Timeout) => Err(StillError::TimedOut),
        Err(RecvTimeoutError::Disconnected) => Err(StillError::SessionEnded),
    }
}

const APP_SESSION_HAS_NO_DISPLAYS: &str = "This session shows one application's window: ask for \
     target app, or connect without app for the displays.";

/// What the core is asked for, from what the agent asked for and what the session lists.
fn core_target(
    requested: StillTarget,
    is_app_session: bool,
    displays: &DisplayList,
) -> Result<CoreTarget, DriverError> {
    if is_app_session && requested != StillTarget::App {
        return Err(refuse(
            DriverErrorKind::Invalid,
            APP_SESSION_HAS_NO_DISPLAYS,
        ));
    }
    match requested {
        StillTarget::App => {
            if !is_app_session {
                return Err(refuse(
                    DriverErrorKind::Invalid,
                    "This session shows a desktop, not one application's window: ask for \
                     target display or all.",
                ));
            }
            Ok(CoreTarget::Window {})
        }
        StillTarget::Display(id) => {
            check_listed(displays)?;
            let display = match id {
                Some(id) => u8::try_from(id)
                    .ok()
                    .filter(|id| displays.displays.iter().any(|listed| listed.id == *id))
                    .ok_or_else(|| {
                        refuse(
                            DriverErrorKind::Invalid,
                            "The host has no display with that id: list_displays shows them.",
                        )
                    })?,
                None => displays.current.ok_or_else(|| {
                    refuse(
                        DriverErrorKind::Failed,
                        "The host has not said which display is shown now: name one with \
                         display.",
                    )
                })?,
            };
            Ok(CoreTarget::Display { display })
        }
        StillTarget::AllDisplays => {
            check_listed(displays)?;
            Ok(CoreTarget::Displays {})
        }
    }
}

/// A session with no list of displays has none to take.
fn check_listed(displays: &DisplayList) -> Result<(), DriverError> {
    if displays.availability == DisplayAvailability::Available && !displays.displays.is_empty() {
        return Ok(());
    }
    Err(refuse(
        DriverErrorKind::Unavailable,
        "This session lists no displays to take: ask for target app, or use screenshot.",
    ))
}

fn driver_still(still: CoreStill) -> Still {
    Still {
        display: still.display.map(u32::from),
        width: still.width,
        height: still.height,
        png: still.png,
    }
}

fn unavailable() -> DriverError {
    refuse(DriverErrorKind::Unavailable, NO_NATIVE_STILLS)
}

fn refuse(kind: DriverErrorKind, message: &str) -> DriverError {
    DriverError::new(kind, message)
}

/// What the agent is told of a still that came to nothing.
fn outcome_error(error: StillError) -> DriverError {
    match error {
        StillError::Host(reason) => host_reason(reason),
        StillError::NotSettled => unavailable(),
        StillError::Busy => refuse(
            DriverErrorKind::Failed,
            "Another native screenshot is under way in this session: try again once it ends.",
        ),
        StillError::InvalidTarget => refuse(
            DriverErrorKind::Invalid,
            "That is not a display id: list_displays shows them.",
        ),
        StillError::Unavailable => refuse(
            DriverErrorKind::Failed,
            "This computer could not start a native screenshot: try again.",
        ),
        StillError::Cancelled => refuse(
            DriverErrorKind::Failed,
            "The native screenshot was cancelled.",
        ),
        StillError::TimedOut => refuse(
            DriverErrorKind::Timeout,
            "The native screenshot did not arrive in time: try again, or ask for one display \
             at a time.",
        ),
        StillError::Protocol => refuse(
            DriverErrorKind::Failed,
            "The host broke the rules of native screenshots, so the session was closed: \
             connect again.",
        ),
        StillError::SessionEnded => refuse(
            DriverErrorKind::Failed,
            "The session ended before the native screenshot did: connect again.",
        ),
    }
}

/// What the host said when it took none.
fn host_reason(reason: StillReason) -> DriverError {
    let (kind, message) = match reason {
        StillReason::Busy => (
            DriverErrorKind::Failed,
            "The host is taking another native screenshot: try again once it ends.",
        ),
        StillReason::UnknownDisplay => (
            DriverErrorKind::Invalid,
            "The host has no display with that id: list_displays shows them.",
        ),
        StillReason::NoWindow => (
            DriverErrorKind::Unavailable,
            "The host shows no window of the application now.",
        ),
        StillReason::NotShown => (
            DriverErrorKind::Unavailable,
            "The host shows nothing it can take a native screenshot of now, as at its login \
             window.",
        ),
        StillReason::Unavailable => (
            DriverErrorKind::Unavailable,
            "The host cannot take a native screenshot now. It may not have Screen Recording \
             access, which only the person at that computer can allow.",
        ),
        StillReason::TooLarge => (
            DriverErrorKind::Invalid,
            "The picture is larger than the host sends in one native screenshot: ask for one \
             display at a time, or use screenshot.",
        ),
        StillReason::CaptureFailed => (
            DriverErrorKind::Failed,
            "The host could not capture the picture: try again.",
        ),
        StillReason::TimedOut => (
            DriverErrorKind::Timeout,
            "The host did not finish the native screenshot in time: try again.",
        ),
        StillReason::Cancelled => (
            DriverErrorKind::Failed,
            "The native screenshot was cancelled.",
        ),
    };
    refuse(kind, message)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rdx_viewer_core::facade::HostDisplay;

    use super::*;

    fn display(id: u8) -> HostDisplay {
        HostDisplay {
            id,
            is_main: id == 1,
            is_builtin: false,
            is_mirrored: false,
            is_selectable: true,
            pixel_width: 3456,
            pixel_height: 2234,
            scale_percent: 200,
            x: 0,
            y: 0,
            width: 1728,
            height: 1117,
            refresh_hz: 120,
            rotation_quarters: 0,
        }
    }

    fn listed(ids: &[u8], current: Option<u8>) -> DisplayList {
        DisplayList {
            availability: DisplayAvailability::Available,
            current,
            switching: false,
            displays: ids.iter().map(|&id| display(id)).collect(),
        }
    }

    fn unlisted() -> DisplayList {
        DisplayList {
            availability: DisplayAvailability::HostUnsupported,
            current: None,
            switching: false,
            displays: Vec::new(),
        }
    }

    #[test]
    fn a_display_is_taken_by_a_listed_id_or_as_the_one_shown_now() {
        let list = listed(&[1, 2], Some(2));
        let target = |requested| core_target(requested, false, &list);
        assert_eq!(
            target(StillTarget::Display(Some(1))),
            Ok(CoreTarget::Display { display: 1 })
        );
        assert_eq!(
            target(StillTarget::Display(None)),
            Ok(CoreTarget::Display { display: 2 })
        );
        assert_eq!(
            target(StillTarget::AllDisplays),
            Ok(CoreTarget::Displays {})
        );
    }

    #[test]
    fn a_target_the_session_cannot_show_is_refused_before_the_host_is_asked() {
        let list = listed(&[1, 2], Some(1));
        // An id the host never listed, one that is no display number at all, and no display
        // shown yet.
        for id in [3, 0, 256] {
            let error = core_target(StillTarget::Display(Some(id)), false, &list).unwrap_err();
            assert_eq!(error.kind, DriverErrorKind::Invalid, "{id}");
        }
        let error =
            core_target(StillTarget::Display(None), false, &listed(&[1], None)).unwrap_err();
        assert_eq!(error.kind, DriverErrorKind::Failed);

        // A desktop session has no application window, and an application's window has no
        // displays to list.
        let error = core_target(StillTarget::App, false, &list).unwrap_err();
        assert_eq!(error.kind, DriverErrorKind::Invalid);
        for requested in [
            StillTarget::Display(None),
            StillTarget::Display(Some(1)),
            StillTarget::AllDisplays,
        ] {
            let error = core_target(requested, true, &list).unwrap_err();
            assert_eq!(error.kind, DriverErrorKind::Invalid, "{requested:?}");
            assert_eq!(error.message, APP_SESSION_HAS_NO_DISPLAYS);
        }
        assert_eq!(
            core_target(StillTarget::App, true, &unlisted()),
            Ok(CoreTarget::Window {})
        );
    }

    #[test]
    fn a_host_that_settled_no_stills_gets_the_sentence_every_driver_gives() {
        let error = outcome_error(StillError::NotSettled);
        assert_eq!(error.kind, DriverErrorKind::Unavailable);
        assert_eq!(error.message, NO_NATIVE_STILLS);
    }

    #[test]
    fn the_outcome_the_core_hands_the_sink_is_the_one_the_call_hears() {
        let (sender, receiver) = mpsc::channel();
        let sink = Outcome(sender);
        sink.outcome(Err(StillError::Busy));
        assert_eq!(heard(&receiver, Duration::ZERO), Err(StillError::Busy));
    }

    #[test]
    fn no_outcome_is_a_timeout_and_a_sink_let_go_of_is_the_end_of_the_session() {
        let (sender, receiver) = mpsc::channel();
        assert_eq!(heard(&receiver, Duration::ZERO), Err(StillError::TimedOut));
        drop(sender);
        assert_eq!(
            heard(&receiver, Duration::ZERO),
            Err(StillError::SessionEnded)
        );
    }
}
