//! The desktop a Linux host shares: the X11 display, or a Wayland compositor's output
//! (docs/linux-capture.md). Both keep the same link contract (phases, grants, packet and frame
//! ages), so the session code sees one desktop.
//!
//! A session that runs on Wayland is shared through Wayland even where XWayland also gives it
//! an X11 display, because that display holds only the X11 windows. `rdx_wayland::Desktop::start`
//! tries wlroots (`wlr-screencopy` + virtual input) first and automatically falls back to the XDG
//! ScreenCast + RemoteDesktop Portal + PipeWire backend on GNOME and KDE; it reports
//! `wayland_compositor_unsupported` only when both wlroots and Portal/PipeWire are unavailable.

// A host without `linux-direct-session` only checks the desktop and serves no session.
#![cfg_attr(not(feature = "linux-direct-session"), allow(dead_code))]

use rdx_x11::DesktopPhase;
use std::time::Duration;

/// Which display server this session's desktop is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    X11,
    Wayland,
}

impl Kind {
    /// The session's display server, from the variables its programs are started with: a
    /// Wayland session names its compositor's socket or says it is Wayland.
    pub(crate) fn of_session() -> Self {
        Self::from_variables(
            std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()),
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        )
    }

    fn from_variables(has_wayland_display: bool, session_type: Option<&str>) -> Self {
        if has_wayland_display || session_type == Some("wayland") {
            Self::Wayland
        } else {
            Self::X11
        }
    }
}

/// Why the desktop refused a packet of input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// No link is ready: the packet is dropped and the desktop goes on.
    NotReady,
    Fault,
}

pub(crate) enum Desktop {
    X11(rdx_x11::Desktop),
    Wayland(rdx_wayland::Desktop),
}

#[derive(Clone)]
pub(crate) enum DesktopHandle {
    X11(rdx_x11::DesktopHandle),
    Wayland(rdx_wayland::DesktopHandle),
}

/// How a desktop ended.
pub(crate) struct Finished {
    pub(crate) cleanup_confirmed: bool,
    pub(crate) is_clean: bool,
    /// Why capture failed, for the host's own output.
    pub(crate) capture_failure: Option<String>,
}

impl Desktop {
    /// Starts the session's desktop. The error is the host's code for it.
    pub(crate) fn start() -> Result<Self, &'static str> {
        match Kind::of_session() {
            Kind::X11 => rdx_x11::Desktop::start(
                rdx_x11::CaptureOptions::new(rdx_x11::MAX_FRAMES_PER_SECOND).unwrap_or_default(),
            )
            .map(Self::X11)
            .map_err(|_| "desktop_start"),
            Kind::Wayland => rdx_wayland::Desktop::start()
                .map(Self::Wayland)
                .map_err(|error| {
                    eprintln!("wayland_desktop {error}");
                    // `rdx_wayland::Desktop::start` already attempted XDG Portal + PipeWire
                    // fallback on NoScreencopy/NoVirtualInput; returning either means both
                    // wlroots and Portal/PipeWire are unavailable.
                    match error {
                        rdx_wayland::WaylandError::NoScreencopy
                        | rdx_wayland::WaylandError::NoVirtualInput => {
                            "wayland_compositor_unsupported"
                        }
                        _ => "desktop_start",
                    }
                }),
        }
    }

    pub(crate) fn handle(&self) -> DesktopHandle {
        match self {
            Self::X11(desktop) => DesktopHandle::X11(desktop.handle()),
            Self::Wayland(desktop) => DesktopHandle::Wayland(desktop.handle()),
        }
    }

    /// Stops the desktop and waits for its thread. Err when that thread could not be joined.
    pub(crate) fn finish(self) -> Result<Finished, ()> {
        match self {
            Self::X11(desktop) => desktop.finish().map_err(|_| ()).map(|report| Finished {
                cleanup_confirmed: report.cleanup_confirmed(),
                is_clean: report.is_clean(),
                capture_failure: match &report.capture_outcome {
                    rdx_x11::CaptureOutcome::Failed(error) => Some(format!("x11_capture {error}")),
                    _ => None,
                },
            }),
            Self::Wayland(desktop) => desktop.finish().map_err(|_| ()).map(|report| Finished {
                cleanup_confirmed: report.cleanup_confirmed(),
                is_clean: report.is_clean(),
                capture_failure: report
                    .fault
                    .filter(|fault| *fault == rdx_wayland::DesktopError::Capture)
                    .map(|fault| format!("wayland_capture {fault}")),
            }),
        }
    }
}

impl DesktopHandle {
    pub(crate) fn channel_changed(&self, connected: bool) {
        match self {
            Self::X11(handle) => handle.channel_changed(connected),
            Self::Wayland(handle) => handle.channel_changed(connected),
        }
    }

    pub(crate) fn enqueue(&self, bytes: &[u8]) -> Result<(), Refused> {
        let not_ready = match self {
            Self::X11(handle) => handle
                .enqueue(bytes)
                .map_err(|error| error == rdx_x11::DesktopError::NotReady),
            Self::Wayland(handle) => handle
                .enqueue(bytes)
                .map_err(|error| error == rdx_wayland::DesktopError::NotReady),
        };
        not_ready.map_err(|not_ready| {
            if not_ready {
                Refused::NotReady
            } else {
                Refused::Fault
            }
        })
    }

    pub(crate) fn queued_input(&self) -> usize {
        match self {
            Self::X11(handle) => handle.queued_input(),
            Self::Wayland(handle) => handle.queued_input(),
        }
    }

    pub(crate) fn take_grant(&self) -> Option<[u8; 24]> {
        match self {
            Self::X11(handle) => handle.take_grant(),
            Self::Wayland(handle) => handle.take_grant(),
        }
    }

    /// Whether a new picture arrived since the last check (consuming it); Err on desktop failure.
    pub(crate) fn has_frame(&self) -> Result<bool, ()> {
        match self {
            Self::X11(handle) => Ok(handle.take_frame().map_err(|_| ())?.is_some()),
            Self::Wayland(handle) => Ok(handle.take_frame().map_err(|_| ())?.is_some()),
        }
    }

    /// Whether the next pictures carry the pointer. The X11 capture never does (the host
    /// draws it in from the frame's sample), so only a Wayland desktop takes it.
    pub(crate) fn set_draws_cursor(&self, draws: bool) {
        if let Self::Wayland(handle) = self {
            handle.set_draws_cursor(draws);
        }
    }

    /// The desktop's effective capture rate in Hz (from RandR or Wayland output mode info,
    /// falling back to 60 Hz when unavailable).
    pub(crate) fn capture_fps(&self) -> u32 {
        match self {
            Self::X11(handle) => handle.capture_fps(),
            Self::Wayland(handle) => handle.capture_fps(),
        }
    }

    pub(crate) fn phase(&self) -> DesktopPhase {
        match self {
            Self::X11(handle) => handle.phase(),
            Self::Wayland(handle) => match handle.phase() {
                rdx_wayland::DesktopPhase::Waiting => DesktopPhase::Waiting,
                rdx_wayland::DesktopPhase::Opening(epoch) => DesktopPhase::Opening(epoch),
                rdx_wayland::DesktopPhase::Ready(epoch) => DesktopPhase::Ready(epoch),
                rdx_wayland::DesktopPhase::Retiring(epoch) => DesktopPhase::Retiring(epoch),
                rdx_wayland::DesktopPhase::Failed => DesktopPhase::Failed,
            },
        }
    }

    /// Whether the desktop failed, or a link retires for a fault.
    pub(crate) fn has_failed(&self) -> bool {
        match self {
            Self::X11(handle) => handle.failure().is_some(),
            Self::Wayland(handle) => handle.failure().is_some(),
        }
    }

    pub(crate) fn stop(&self) {
        match self {
            Self::X11(handle) => handle.stop(),
            Self::Wayland(handle) => handle.stop(),
        }
    }
}

/// One picture of the session's desktop for the device list's thumbnail: width, height, row
/// stride in bytes and BGRA rows.
pub(crate) fn snapshot(limit: Duration) -> Result<(u32, u32, usize, Vec<u8>), &'static str> {
    match Kind::of_session() {
        Kind::X11 => {
            let frame = rdx_x11::snapshot(limit).map_err(|_| "capture_failed")?;
            let geometry = frame.geometry();
            let (width, height) = geometry.dimensions();
            let stride = geometry.stride();
            Ok((width.into(), height.into(), stride, frame.into_pixels()))
        }
        Kind::Wayland => rdx_wayland::snapshot(limit)
            .map(|frame| {
                (
                    frame.width,
                    frame.height,
                    frame.width as usize * 4,
                    frame.bgra,
                )
            })
            .map_err(|_| "capture_failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::Kind;

    #[test]
    fn a_wayland_session_is_shared_through_wayland_even_with_an_x11_display() {
        assert_eq!(Kind::from_variables(true, Some("wayland")), Kind::Wayland);
        // XWayland gives a Wayland session a DISPLAY too, which holds only its X11 windows.
        assert_eq!(Kind::from_variables(true, Some("x11")), Kind::Wayland);
        assert_eq!(Kind::from_variables(false, Some("wayland")), Kind::Wayland);
        assert_eq!(Kind::from_variables(false, Some("x11")), Kind::X11);
        assert_eq!(Kind::from_variables(false, None), Kind::X11);
    }
}
