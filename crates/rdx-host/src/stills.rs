//! Native stills (the native-screenshot design, docs/superpowers/specs/2026-11-03-native-screenshot-design.md,
//! "The host"): the host's half of the loop of a session that settled `stills`. The wire's rules (one still at a
//! time, `busy`, `cancelled`, the order of `begin`, chunks and `complete`) are `rdx_session::still::StillHost`'s;
//! this adds what only the host knows: what a request's target is on this host, the hand-off to the platform that
//! takes the still on a thread of its own, the [`HAND_OFF_WAIT`] it is given, and that a result after a cancel, a
//! timeout or [`Stills::stop`] is dropped. Pure: the platform is only asked and polled, and the clock is any
//! monotonic one the caller keeps from the session's start.

use crate::display_switch::DisplayKey;
use rdx_session::{
    still::{StillHost, StillId, StillMessage, StillReason, StillTarget, TakenImage},
    Error,
};
use std::time::Duration;

/// How long the platform has to give a still's result once it was handed the target.
pub const HAND_OFF_WAIT: Duration = Duration::from_secs(15);

/// What the platform takes a still of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The application window the session shows.
    Window,
    /// These displays, in this order, one image each.
    Displays(Vec<DisplayKey>),
}

/// A request's target as the loop resolved it against what the session shows: the window, or displays with the
/// session's id of each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    Window,
    Displays(Vec<(u8, DisplayKey)>),
}

/// What the platform gives for a still: a PNG for each of the target's displays in order, or one for the window;
/// or why it took none (`unavailable`, `not_shown`, `too_large`, `capture_failed` or `timed_out`).
pub type Taken = Result<Vec<Vec<u8>>, StillReason>;

/// What the machine asks of the host. Every method answers at once.
pub trait StillPlatform {
    /// Takes a still of `target` on a thread of the platform's own, as still `serial`.
    fn begin(&self, serial: u64, target: Target);
    /// A still's result once the platform has one, with the serial it was begun as; None when nothing is new.
    fn take_result(&self) -> Option<(u64, Taken)>;
    /// The machine no longer waits for still `serial`: whatever the platform would give is dropped.
    fn cancel(&self, serial: u64);
}

/// The still the platform takes: its name, the serial it was handed over as and when, and the session's id of the
/// display each image shows (None for the window).
struct Taking {
    id: StillId,
    serial: u64,
    since: Duration,
    displays: Vec<Option<u8>>,
}

/// The stills of one session. The session's loop owns it, feeds it the viewer's still signals, turns it with the
/// platform and writes what [`Self::due`] gives on the still lane, one message at a time.
#[derive(Default)]
pub struct Stills {
    host: StillHost,
    taking: Option<Taking>,
    serial: u64,
    /// The message the lane has not taken yet.
    held: Option<StillMessage>,
}

impl Stills {
    pub fn new() -> Self {
        Self::default()
    }

    /// One still signal of the viewer at `now`. A request the wire lets through is resolved with `resolve` and
    /// handed to the platform, or answered with why it did not resolve; a cancel of the still the platform takes
    /// tells the platform so. A protocol error ends the session.
    pub fn receive(
        &mut self,
        message: StillMessage,
        now: Duration,
        platform: &dyn StillPlatform,
        resolve: impl FnOnce(StillTarget) -> Result<Resolved, StillReason>,
    ) -> Result<(), Error> {
        let take = self.host.receive(message)?;
        self.let_go_unless_open(platform);
        let Some(take) = take else {
            return Ok(());
        };
        let (target, displays) = match resolve(take.target) {
            Err(reason) => {
                self.host.fail(&take.id, reason);
                return Ok(());
            }
            Ok(Resolved::Window) => (Target::Window, vec![None]),
            Ok(Resolved::Displays(listed)) => {
                let ids = listed.iter().map(|(id, _)| Some(*id)).collect();
                let keys = listed.into_iter().map(|(_, key)| key).collect();
                (Target::Displays(keys), ids)
            }
        };
        self.serial += 1;
        platform.begin(self.serial, target);
        self.taking = Some(Taking {
            id: take.id,
            serial: self.serial,
            since: now,
            displays,
        });
        Ok(())
    }

    /// One turn at `now`: the platform's result for the still it takes goes to the wire's rules, one it has not
    /// given within [`HAND_OFF_WAIT`] is answered `timed_out`, and any other result is dropped.
    pub fn turn(&mut self, now: Duration, platform: &dyn StillPlatform) {
        while let Some((serial, taken)) = platform.take_result() {
            let Some(taking) = self.taking.take_if(|taking| taking.serial == serial) else {
                continue;
            };
            // An image for each display, or the still answers nothing it was asked.
            let taken = taken.and_then(|pngs| {
                (pngs.len() == taking.displays.len())
                    .then(|| {
                        let images = taking.displays.iter().zip(pngs);
                        images
                            .map(|(display, png)| TakenImage {
                                display: *display,
                                png,
                            })
                            .collect()
                    })
                    .ok_or(StillReason::CaptureFailed)
            });
            self.host.taken(&taking.id, taken);
        }
        let expired = self
            .taking
            .take_if(|taking| now >= taking.since + HAND_OFF_WAIT);
        if let Some(taking) = expired {
            platform.cancel(taking.serial);
            self.host.fail(&taking.id, StillReason::TimedOut);
        }
    }

    /// The message for the still lane now, which stays due until [`Self::sent`].
    pub fn due(&mut self) -> Option<&StillMessage> {
        if self.held.is_none() {
            self.held = self.host.next_message();
        }
        self.held.as_ref()
    }

    /// The message [`Self::due`] gave went into the lane.
    pub fn sent(&mut self) {
        self.held = None;
    }

    /// When the machine next has something to do by the clock: the end of the hand-off wait.
    pub fn due_at(&self) -> Option<Duration> {
        self.taking
            .as_ref()
            .map(|taking| taking.since + HAND_OFF_WAIT)
    }

    /// The session is ending: the platform's still is let go of, and nothing more is due.
    pub fn stop(&mut self, platform: &dyn StillPlatform) {
        if let Some(taking) = self.taking.take() {
            platform.cancel(taking.serial);
        }
        self.host = StillHost::new();
        self.held = None;
    }

    /// The still the platform takes is let go of once the wire no longer has it open: the viewer cancelled it.
    fn let_go_unless_open(&mut self, platform: &dyn StillPlatform) {
        let open = self.host.open();
        if let Some(taking) = self.taking.take_if(|taking| open != Some(&taking.id)) {
            platform.cancel(taking.serial);
        }
    }
}

#[cfg(test)]
mod tests;
