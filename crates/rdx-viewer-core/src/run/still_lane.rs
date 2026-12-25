//! The session's stills (`ViewerSession::still_for`): one at a time, asked for and cancelled on
//! the still lane, received through the session crate's `StillViewer`, which checks the host's
//! messages and the images before anyone sees them.
//!
//! Each call hears one outcome, given away from this thread (`crate::still`): its stills, the
//! host's reason, or why the core gave up on it. A call that is cancelled, or runs past its
//! deadline, is told so at once; the host is told to stop, and what it sent before it read that
//! is let go of until its end of the still arrives, during which another call is `Busy`.

use crate::facade::{StillError, StillTarget, STILL_DEADLINE};
use crate::still::StillCall;
use rdx_session::still::{Received, RequestError, StillMessage, StillViewer};
use rdx_session::{Error, SendReceipt, Session};
use std::num::NonZeroU64;
use std::time::Duration;

/// How long the host has to end a still the lane gave up on (cancelled, or past its deadline),
/// from the cancel: past it the session ends as a protocol error, rather than every later still
/// being `Busy` for the rest of the session.
pub(super) const GIVEN_UP_DEADLINE: Duration = Duration::from_secs(30);

/// The call whose still the host is asked for.
struct Open {
    operation: NonZeroU64,
    /// None once the call was told how it ended, while the host's end of it is still due.
    call: Option<StillCall>,
    /// The call's deadline while it waits, then the host's to end the still given up on.
    deadline: Duration,
}

pub(super) struct StillLane {
    is_settled: bool,
    viewer: StillViewer,
    open: Option<Open>,
    /// The message the lane has not taken yet: a request or a cancel.
    outgoing: Option<StillMessage>,
    /// The message that is being written. No other is given to the lane until it was seen
    /// through.
    receipt: Option<SendReceipt>,
}

impl StillLane {
    /// The lane of a session that settled `stills`, or of one that did not, whose every call
    /// hears that.
    pub(super) fn new(is_settled: bool) -> Self {
        Self {
            is_settled,
            viewer: StillViewer::new(),
            open: None,
            outgoing: None,
            receipt: None,
        }
    }

    /// A call of `still_for`, at `now` on the core's clock.
    pub(super) fn ask(&mut self, target: StillTarget, call: StillCall, now: Duration) {
        if !self.is_settled {
            return call.give(Err(StillError::NotSettled));
        }
        let request = match self.viewer.request(target) {
            Ok(request) => request,
            Err(RequestError::Busy) => return call.give(Err(StillError::Busy)),
            Err(RequestError::InvalidTarget) => return call.give(Err(StillError::InvalidTarget)),
            Err(RequestError::Entropy) => return call.give(Err(StillError::Unavailable)),
        };
        self.outgoing = Some(request);
        self.open = Some(Open {
            operation: call.operation(),
            call: Some(call),
            deadline: now + STILL_DEADLINE,
        });
    }

    /// A call of `still_cancel_for`, at `now`.
    pub(super) fn cancel(&mut self, operation: NonZeroU64, now: Duration) {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.operation == operation)
        {
            self.give_up(StillError::Cancelled, now);
        }
    }

    /// The call under way runs past its deadline. An error when the host did not end a still
    /// that was given up on in time, which ends the session.
    pub(super) fn due(&mut self, now: Duration) -> Result<(), Error> {
        let Some(open) = &self.open else {
            return Ok(());
        };
        if now < open.deadline {
            return Ok(());
        }
        if open.call.is_some() {
            self.give_up(StillError::TimedOut, now);
            return Ok(());
        }
        self.end(StillError::SessionEnded);
        Err(Error::InvalidProtocol)
    }

    /// When the still under way runs out of time: the call's deadline, then, once it was given
    /// up on, the host's to end it. None without one.
    pub(super) fn deadline(&self) -> Option<Duration> {
        self.open.as_ref().map(|open| open.deadline)
    }

    /// Tells the call under way that it ended with `error`, and the host to stop, which has
    /// [`GIVEN_UP_DEADLINE`] from `now` to end it. A request the lane has not taken yet is let
    /// go of, since the host knows nothing of it.
    fn give_up(&mut self, error: StillError, now: Duration) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let Some(call) = open.call.take() else {
            return;
        };
        open.deadline = now + GIVEN_UP_DEADLINE;
        let is_unsent = matches!(self.outgoing, Some(StillMessage::Request { .. }));
        if is_unsent {
            self.outgoing = None;
            self.viewer.withdraw();
            self.open = None;
        } else {
            self.outgoing = self.viewer.cancel();
        }
        call.give(Err(error));
    }

    /// One still signal from the host. An error when it broke the still's rules, which ends
    /// the session: the call under way hears that.
    pub(super) fn receive(&mut self, message: StillMessage) -> Result<(), Error> {
        let received = match self.viewer.receive(message) {
            Ok(received) => received,
            Err(error) => {
                self.end(StillError::Protocol);
                return Err(error);
            }
        };
        let outcome = match received {
            Some(Received::Stills(stills)) => Ok(stills),
            Some(Received::Failed(reason)) => Err(StillError::Host(reason)),
            // On its way, or the end of a still that was given up on.
            None if self.viewer.is_open() => return Ok(()),
            None => {
                self.open = None;
                return Ok(());
            }
        };
        if let Some(call) = self.open.take().and_then(|open| open.call) {
            call.give(outcome);
        }
        Ok(())
    }

    /// The session ends, or lost its connection: the call under way hears `error`.
    pub(super) fn end(&mut self, error: StillError) {
        if let Some(call) = self.open.take().and_then(|open| open.call) {
            call.give(Err(error));
        }
        self.viewer.withdraw();
        self.outgoing = None;
    }

    /// Whether a message waits for the lane or is being written.
    pub(super) fn is_writing(&self) -> bool {
        self.outgoing.is_some() || self.receipt.is_some()
    }

    /// Gives the lane the message that waits, once the one before it was written. An error is
    /// the session's: a write that failed took the connection with it.
    pub(super) fn send(&mut self, session: &mut Session) -> Result<(), Error> {
        if let Some(receipt) = &mut self.receipt {
            if receipt.try_complete()?.is_none() {
                return Ok(());
            }
            self.receipt = None;
        }
        let Some(message) = self.outgoing.take() else {
            return Ok(());
        };
        match session.enqueue_still(message.clone()) {
            Ok(Some(receipt)) => self.receipt = Some(receipt),
            // The lane is this thread's alone and was empty: it takes the message next time.
            Ok(None) => self.outgoing = Some(message),
            // A message the lane does not carry was this side's to make, and nothing was sent:
            // the host knows nothing of the still.
            Err(Error::InvalidProtocol) => self.end(StillError::NotSettled),
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
