//! The viewer's box and the quality scale, and the size of the picture they give the encoder,
//! for a host whose pump scales what it captures before the encoder takes it: the Windows host
//! (`windows_direct.rs`) and the Linux host (`linux_direct.rs`, docs/direct.md §23.4). This is
//! the macOS host's `HostViewport`, with the encoder's output in the place of capture's size;
//! both hosts size by the same capture size rules (`capture_size_rules.h`).

#[cfg(target_os = "linux")]
use rdx_host::capture_size::{quality_plan, Size};
use rdx_input::viewport::{self, Viewport, ViewportPolicy};
#[cfg(target_os = "windows")]
use rdx_win_desktop::capture_size::{quality_plan, Size};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, &'static str>;

/// The viewer's box and the quality scale, and the output size they give the encoder.
#[derive(Default)]
pub(crate) struct Sizing {
    /// The session settled `viewport`.
    pub(crate) negotiated: bool,
    /// The session settled `quality`: the viewer's box is composed with the scale before
    /// the policy takes it, and what the encoder is given is reported.
    pub(crate) quality: bool,
    /// The longest edge of the picture the session's encoder takes (the software encoder's,
    /// `direct_media::long_edge_ceiling`); None for the capture size rules' own bounds.
    pub(crate) long_edge_ceiling: Option<u32>,
    pub(crate) policy: ViewportPolicy,
    pub(crate) origin: Option<Instant>,
    /// The viewer's newest box, before the scale; None for native.
    pub(crate) requested: Option<Viewport>,
    /// The newest SetQuality's long edge in permille of native; None for 1000.
    pub(crate) scale_permille: Option<u16>,
    /// The display's pixels, as the pump last saw them.
    pub(crate) native: Option<Size>,
    /// Capture's sampling rate, as the pump last saw it; 0 before.
    pub(crate) rate_hz: u32,
    /// The composed box the policy was last asked for, with the viewer's box it came from.
    pub(crate) asked: Option<(Viewport, Viewport)>,
    /// The viewer's box and the composed box last applied.
    pub(crate) applied: Option<(Viewport, Viewport)>,
    /// The box the encoder's output goes by: the one the policy gave last.
    pub(crate) in_force: Option<Viewport>,
    /// What the encoder encodes since the newest change, for the controller.
    pub(crate) report: Option<rdx_direct_media::host::Capture>,
}

fn edges(viewport: Viewport) -> Size {
    let (width, height) = viewport.edges();
    Size {
        width: width.into(),
        height: height.into(),
    }
}

/// A box as the viewport the policy applies, 0 x 0 being native.
fn as_viewport(size: Size) -> Option<Viewport> {
    Some(match (size.width, size.height) {
        (0, 0) => Viewport::Native,
        (width, height) => Viewport::Pixels {
            width: u16::try_from(width).ok()?,
            height: u16::try_from(height).ok()?,
        },
    })
}

impl Sizing {
    fn now(&mut self) -> Duration {
        self.origin.get_or_insert_with(Instant::now).elapsed()
    }

    /// The box a display is fitted into for `viewport`: its edges, each held within the
    /// encoder's longest edge where it has one, native taken as that square.
    fn boxed(&self, viewport: Viewport) -> Size {
        let edges = edges(viewport);
        match (self.long_edge_ceiling, edges) {
            (None, _) => edges,
            (
                Some(ceiling),
                Size {
                    width: 0,
                    height: 0,
                },
            ) => Size {
                width: ceiling,
                height: ceiling,
            },
            (Some(ceiling), Size { width, height }) => Size {
                width: width.min(ceiling),
                height: height.min(ceiling),
            },
        }
    }

    /// The output size for a display of `native` pixels: the display fitted into the box in
    /// force by the rules a Mac captures by, native included.
    pub(crate) fn target(&self, native: Size) -> Option<Size> {
        let boxed = self.boxed(self.in_force.unwrap_or(Viewport::Native));
        quality_plan(native, boxed, 1000).map(|plan| plan.capture)
    }

    /// The composed box for the policy, with the viewer's box it came from: the viewer's own
    /// box until the display is known, or when the composition fails.
    fn compose(&self) -> (Viewport, Viewport) {
        let requested = self.requested.unwrap_or(Viewport::Native);
        let permille = self.scale_permille.unwrap_or(1000);
        let composed = self
            .native
            .and_then(|native| quality_plan(native, self.boxed(requested), permille))
            .and_then(|plan| as_viewport(plan.boxed));
        (composed.unwrap_or(requested), requested)
    }

    /// `composed` was applied: what is encoded becomes the report.
    fn applied(&mut self, composed: Viewport) {
        let requested = match self.asked {
            Some((asked, requested)) if asked == composed => requested,
            _ => composed,
        };
        self.applied = Some((requested, composed));
        self.publish();
    }

    /// Reports what is encoded of the box applied last, or of native before any, on the
    /// display as it is now. Nothing until the display is known.
    fn publish(&mut self) {
        let Some(native) = self.native else {
            return;
        };
        let (requested, composed) = self.applied.unwrap_or((Viewport::Native, Viewport::Native));
        let fit = quality_plan(native, self.boxed(requested), 1000).map(|plan| plan.fit);
        let encoded = quality_plan(native, self.boxed(composed), 1000).map(|plan| plan.capture);
        let (Some(fit), Some(encoded)) = (fit, encoded) else {
            return;
        };
        self.report = Some(rdx_direct_media::host::Capture {
            native_width: native.width,
            native_height: native.height,
            fit_width: fit.width,
            fit_height: fit.height,
            width: encoded.width,
            height: encoded.height,
            rate_hz: 0,
        });
    }

    /// Asks the policy for the viewer's box composed with the scale, unless that is the box
    /// asked last. A box that composes to the one in force changes no output, only its fit,
    /// which is reported, and withdraws a box that still waits to be applied.
    fn ask(&mut self) {
        let (composed, requested) = self.compose();
        let current = self.asked.map_or(Viewport::Native, |(asked, _)| asked);
        self.asked = Some((composed, requested));
        let in_force = self.applied.map_or(Viewport::Native, |(_, boxed)| boxed);
        if composed == in_force {
            if current != in_force {
                let now = self.now();
                self.policy.request(composed, now);
            }
            self.applied(composed);
        } else if composed != current {
            let now = self.now();
            self.policy.request(composed, now);
        }
    }

    /// The display's pixels as the pump sees them; returns whether a report waits. A new
    /// display, in a session that settled `quality`, reports what is encoded at the box in
    /// force, then asks for the box its scale composes.
    pub(crate) fn note_display(&mut self, native: Size) -> bool {
        if native.width < 2 || native.height < 2 || self.native == Some(native) {
            return false;
        }
        self.native = Some(native);
        if !self.quality {
            return false;
        }
        self.publish();
        self.ask();
        self.report.is_some()
    }

    /// Capture's sampling rate as the pump sees it; returns whether a report waits. A new
    /// rate, in a session that settled `quality`, reports what is encoded again, so the
    /// controller takes the rate with it (`take_quality_capture`).
    pub(crate) fn note_rate(&mut self, rate_hz: u32) -> bool {
        if rate_hz == 0 || self.rate_hz == rate_hz {
            return false;
        }
        self.rate_hz = rate_hz;
        if !self.quality {
            return false;
        }
        self.publish();
        self.report.is_some()
    }

    pub(crate) fn set_scale(&mut self, long_edge_permille: u16) {
        if !self.quality || self.scale_permille == Some(long_edge_permille) {
            return;
        }
        self.scale_permille = Some(long_edge_permille);
        self.ask();
    }

    /// Consumes a viewport packet from a viewer that settled the feature; anything else
    /// belongs to someone else.
    pub(crate) fn intercept(&mut self, bytes: &[u8]) -> Result<bool> {
        if !self.negotiated {
            return Ok(false);
        }
        match viewport::decode(bytes) {
            None => Ok(false),
            Some(Ok(requested)) if self.quality => {
                self.requested = Some(requested);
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

    /// The box to give the encoder now, if one is due; returns whether a report waits.
    pub(crate) fn due(&mut self) -> bool {
        let now = self.now();
        let Some(due) = self.policy.due(now) else {
            return false;
        };
        self.in_force = Some(due);
        if self.quality {
            self.applied(due);
        }
        self.report.is_some()
    }
}
