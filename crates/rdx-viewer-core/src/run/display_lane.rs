//! The session thread's part of the host's displays
//! (`docs/superpowers/specs/2026-10-09-display-switch-design.md`, sections 4 and 6): what a
//! DISPLAY_STATE does, when a choice and a DISPLAY_READY go out, when a switch is over, and
//! the key-frame wait an attempt holds meanwhile.
//!
//! Nothing goes out on a session whose settled list lacks `displays`: a host that did not
//! answer with it takes a display message for malformed input and ends the session, and one
//! that sends a DISPLAY_STATE anyway, or one this viewer cannot read, breaks the protocol.
//!
//! A switch is over once a frame of the new picture was shown (`FramePath::has_shown`), not
//! when its state arrived: frames and states ride different paths, and neither orders the
//! other. Until then no input goes out (`Shared::pause_input_while_switching`), and the
//! running attempt's endpoint holds its key-frame wait, as does one that starts meanwhile.
//! A picture of no display has no frame to wait for: it ends at once and is answered with no
//! DISPLAY_READY, so the host goes on holding input. A choice the host has not answered in
//! [`ANSWER_WAIT`] is given up as a display it could not show; input then waits for the
//! host's next grant, as it does after any switch.

use super::{Running, BROKEN, RECEIPT_POLL};
use crate::clock;
use crate::displays::{reason_word, words, Picture};
use crate::facade::{
    DisplayAvailability, DisplayReason, DisplayRefusal, DisplaySwitch, LogCategory, LogLevel,
    SessionState,
};
use crate::shared::Told;
use rdx_input::displays::{
    decode_state, encode_ready, encode_select, Ready, Spacing, SEND_INTERVAL,
};
use rdx_session::{Error, SendReceipt};
use std::time::Duration;

/// How long a choice may go unanswered before the session gives it up.
const ANSWER_WAIT: Duration = Duration::from_secs(3);

/// The host's displays as the session's thread holds them.
pub(super) struct DisplayLane {
    /// The session settled `displays`.
    is_settled: bool,
    /// `StartOptions::display`, until the host's first list arrives.
    start: Option<u8>,
    /// The newest picture that waits to be shown.
    awaiting: Option<Picture>,
    /// The DISPLAY_READY that waits to go out, at most four a second.
    readies: Spacing<Ready>,
    select_receipt: Option<SendReceipt>,
    ready_receipt: Option<SendReceipt>,
    /// The attempt whose endpoint was told to hold its key-frame wait.
    held: Option<u32>,
}

impl DisplayLane {
    pub(super) fn new(is_settled: bool, start: Option<u8>) -> Self {
        Self {
            is_settled,
            start,
            awaiting: None,
            readies: Spacing::new(SEND_INTERVAL),
            select_receipt: None,
            ready_receipt: None,
            held: None,
        }
    }

    /// A message is being written.
    pub(super) fn is_writing(&self) -> bool {
        self.select_receipt.is_some() || self.ready_receipt.is_some()
    }
}

impl Running {
    /// The host answered: the list says whether it offers a choice, and a session started
    /// for a display other than the main one on a host that offers none says so.
    pub(super) fn start_displays(&mut self) {
        let lane = &mut self.displays;
        let availability = if lane.is_settled {
            DisplayAvailability::Available
        } else {
            DisplayAvailability::HostUnsupported
        };
        let is_unhonoured = !lane.is_settled && lane.start.is_some_and(|position| position != 1);
        self.shared.with_displays(|cell| {
            cell.availability = availability;
            if is_unhonoured {
                cell.told = Some(words::UNSUPPORTED.to_owned());
            }
        });
        // A host that offers no choice sends no state: its list is given here, once.
        if let Some(list) = self.shared.with_displays(|cell| cell.changed_list()) {
            self.shared.tell(Told::Displays(list));
        }
    }

    /// A DISPLAY_STATE from the host, beyond the bound of signals a second or not: the
    /// newest state is the one that counts. `Some` when it ends the session.
    pub(super) fn on_display_state(
        &mut self,
        message: &[u8],
        now: Duration,
        is_within_bound: bool,
    ) -> Option<SessionState> {
        // The session lets one through only where both ends settled `displays`.
        if !self.displays.is_settled {
            return Some(BROKEN);
        }
        let Ok(state) = decode_state(message) else {
            let line = "the host sent a display state this viewer cannot read";
            self.shared.log.error(LogCategory::Session, line.to_owned());
            return Some(BROKEN);
        };
        if !is_within_bound {
            let line = "display states arrived faster than they are read";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Session, line, now);
        }
        let arrived = self.shared.with_displays(|cell| cell.arrive(state));
        if let Some(refused) = arrived.refused {
            let switch = self.shared.with_displays(|cell| {
                cell.told = Some(words::NOT_SHOWN.to_owned());
                DisplaySwitch {
                    display: cell.list().current,
                    reason: cell.current_reason(),
                    refused: Some(refused),
                }
            });
            let line = "the host refused the display asked for";
            self.shared
                .log
                .notice(LogCategory::Session, line.to_owned());
            self.shared.tell(Told::DisplaySwitched(switch));
        }
        if let Some(picture) = arrived.picture {
            self.displays.awaiting = Some(picture);
            // The host ended the lease before it sent the state: the switch holds input from
            // here, even for a picture that is over at once, so what was held is let go.
            if picture.is_switch {
                self.shared.with_displays(|cell| cell.is_switching = true);
                self.shared.pause_input_while_switching();
                self.mic.on_display_switch(&self.shared);
            }
        }
        if arrived.is_first {
            self.ask_start_display(now);
        }
        None
    }

    /// `StartOptions::display` with the host's first list: the display at that place in it
    /// is asked for, unless it is shown already. A place beyond the list leaves the main
    /// display, and the session says so.
    fn ask_start_display(&mut self, now: Duration) {
        let Some(position) = self.displays.start.take() else {
            return;
        };
        let is_asked = self.shared.with_displays(|cell| {
            let list = cell.list();
            let wanted = usize::from(position)
                .checked_sub(1)
                .and_then(|index| list.displays.get(index));
            match wanted {
                None => {
                    cell.told = Some(words::out_of_range(list.displays.len()));
                    false
                }
                Some(display) if !display.is_selectable => {
                    cell.told = Some(words::NOT_SHOWN.to_owned());
                    false
                }
                Some(display) if list.current == Some(display.id) => false,
                Some(display) => {
                    cell.ask(display.id, now);
                    true
                }
            }
        });
        if is_asked {
            self.shared.pause_input_while_switching();
        }
    }

    /// What of the host's displays is due at `now`: a switch that is over, the input and
    /// the key-frame wait it holds, the list the shell is given, and the messages that go
    /// out. `Err` when the connection ended under a write.
    pub(super) fn displays_due(&mut self, now: Duration) -> Result<(), Error> {
        if !self.displays.is_settled {
            return Ok(());
        }
        complete(&mut self.displays.select_receipt)?;
        complete(&mut self.displays.ready_receipt)?;
        self.give_up_unanswered(now);
        self.finish_switch(now);
        let is_awaited = self
            .displays
            .awaiting
            .is_some_and(|picture| picture.is_switch);
        self.shared.with_displays(|cell| cell.settle(is_awaited));
        self.shared.pause_input_while_switching();
        self.hold_key_wait();
        if let Some(list) = self.shared.with_displays(|cell| cell.changed_list()) {
            self.shared.tell(Told::Displays(list));
        }
        self.send_select(now)?;
        self.send_ready(now)
    }

    /// A choice the host has not answered in [`ANSWER_WAIT`] is given up as a display it
    /// could not show, with any copy of it that waits to go out. The picture stays.
    fn give_up_unanswered(&mut self, now: Duration) {
        let given_up = self.shared.with_displays(|cell| {
            cell.asked.filter(|asked| now >= asked.at + ANSWER_WAIT)?;
            cell.asked = None;
            cell.selects.take(now);
            cell.told = Some(words::NOT_SHOWN.to_owned());
            Some(DisplaySwitch {
                display: cell.list().current,
                reason: cell.current_reason(),
                refused: Some(DisplayRefusal::CaptureFailed),
            })
        });
        if let Some(switch) = given_up {
            let line = "the host did not answer the display asked for";
            self.shared
                .log
                .notice(LogCategory::Session, line.to_owned());
            self.shared.tell(Told::DisplaySwitched(switch));
        }
    }

    /// The picture waited for was shown: DISPLAY_READY goes out where the host holds input
    /// for it, and the shell, the log and the journal hear of it. A picture of no display
    /// is over at once and has no frame to answer for, so it is sent none.
    fn finish_switch(&mut self, now: Duration) {
        let Some(picture) = self.displays.awaiting else {
            return;
        };
        // A host with no display to show sends no frame of it.
        let is_shown = picture.display.is_none()
            || self
                .shared
                .frames
                .has_shown(picture.layout_gen, clock::now_us());
        if !is_shown {
            return;
        }
        self.displays.awaiting = None;
        if picture.needs_ready && picture.display.is_some() {
            self.displays.readies.offer(Ready {
                picture_gen: picture.picture_gen,
            });
        }
        let switch_ms = picture
            .requested_at
            .map(|at| u64::try_from(now.saturating_sub(at).as_millis()).unwrap_or(u64::MAX));
        self.shared
            .with_displays(|cell| tell_of(&mut cell.told, &picture));
        let display = picture
            .display
            .map_or_else(|| "none".to_owned(), |id| id.to_string());
        let took = switch_ms.map_or_else(String::new, |ms| format!(", switch {ms} ms"));
        let line = format!(
            "display {display} shown, reason {}{took}",
            reason_word(picture.reason)
        );
        self.shared.log.notice(LogCategory::Session, line);
        #[cfg(feature = "development")]
        self.shared.dev.record(
            "display",
            crate::journal::display_record(&picture, switch_ms),
        );
        self.shared.tell(Told::DisplaySwitched(DisplaySwitch {
            display: picture.display,
            reason: picture.reason,
            refused: None,
        }));
    }

    /// The running attempt's endpoint holds its key-frame wait while a switch is under way,
    /// and lets it go after. An attempt that starts during a switch is held too.
    fn hold_key_wait(&mut self) {
        let is_switching = self.shared.with_displays(|cell| cell.is_switching);
        let running = self
            .attempt
            .as_ref()
            .filter(|attempt| attempt.end.is_none());
        match (is_switching, running) {
            (true, Some(attempt)) if self.displays.held != Some(attempt.id) => {
                attempt.endpoint.hold_key_wait(true);
                self.displays.held = Some(attempt.id);
            }
            (false, running) if self.displays.held.is_some() => {
                if let Some(attempt) =
                    running.filter(|attempt| Some(attempt.id) == self.displays.held)
                {
                    attempt.endpoint.hold_key_wait(false);
                }
                self.displays.held = None;
            }
            _ => {}
        }
    }

    /// Gives the control lane the choice that is due, one at a time. One the lane does not
    /// carry is the host not taking them after all: nothing waits for its answer.
    fn send_select(&mut self, now: Duration) -> Result<(), Error> {
        if self.displays.select_receipt.is_some() {
            return Ok(());
        }
        let Some(select) = self.shared.with_displays(|cell| cell.selects.due(now)) else {
            return Ok(());
        };
        // The cell lets no id or serial of 0 in, so this is the core's own bug.
        let encoded = encode_select(select);
        let sent = match encoded {
            Ok(message) => self.session.enqueue_control(&message),
            Err(_) => Err(Error::InvalidProtocol),
        };
        match sent {
            Ok(Some(receipt)) => {
                self.displays.select_receipt = Some(receipt);
                self.shared.with_displays(|cell| {
                    // A newer choice made since stays owed, and goes after the interval.
                    if let Some(taken) = cell.selects.take(now).filter(|taken| *taken != select) {
                        cell.selects.offer(taken);
                    }
                });
            }
            // A full lane: the choice stays owed.
            Ok(None) => {}
            Err(error) => {
                self.not_carried(error, "control")?;
                self.shared.with_displays(|cell| {
                    cell.selects.take(now);
                    cell.asked = None;
                });
            }
        }
        Ok(())
    }

    /// The DISPLAY_READY owed, while it is of the host's newest picture: one of a picture a
    /// newer state replaced is dropped, never sent. `at` is when to look.
    fn owed_ready(&self, at: Duration) -> Option<Ready> {
        let ready = self.displays.readies.due(at)?;
        let newest = self
            .shared
            .with_displays(|cell| cell.state.as_ref().map(|state| state.picture_gen));
        (newest == Some(ready.picture_gen)).then_some(ready)
    }

    /// Gives the control lane the DISPLAY_READY that is due, one at a time.
    fn send_ready(&mut self, now: Duration) -> Result<(), Error> {
        if self.displays.ready_receipt.is_some() {
            return Ok(());
        }
        let Some(ready) = self.owed_ready(now) else {
            return Ok(());
        };
        let lane = &mut self.displays;
        let Ok(message) = encode_ready(ready) else {
            lane.readies.take(now);
            return Ok(());
        };
        match self.session.enqueue_control(&message) {
            Ok(Some(receipt)) => {
                lane.ready_receipt = Some(receipt);
                lane.readies.take(now);
            }
            Ok(None) => {}
            Err(error) => {
                self.not_carried(error, "control")?;
                self.displays.readies.take(now);
            }
        }
        Ok(())
    }

    /// When something of the host's displays is due next without a wake: a picture that
    /// waits to be shown is looked for, and a write under way is seen through.
    pub(super) fn displays_due_at(&self, now: Duration) -> Option<Duration> {
        let lane = &self.displays;
        if !lane.is_settled {
            return None;
        }
        let poll = (lane.awaiting.is_some() || lane.is_writing()).then_some(now + RECEIPT_POLL);
        let select = self
            .shared
            .with_displays(|cell| cell.selects.due_at())
            .filter(|_| lane.select_receipt.is_none());
        // An owed one of an older picture waits for nothing.
        let ready = lane
            .readies
            .due_at()
            .filter(|_| lane.ready_receipt.is_none() && self.owed_ready(Duration::MAX).is_some());
        let answer = self
            .shared
            .with_displays(|cell| cell.asked.map(|asked| asked.at + ANSWER_WAIT));
        // One that could not be given to a full lane is tried again soon.
        let message = [select, ready]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.max(now + RECEIPT_POLL));
        [poll, message, answer].into_iter().flatten().min()
    }
}

/// Sees a write through: `Err` when the connection ended under it.
pub(super) fn complete(receipt: &mut Option<SendReceipt>) -> Result<(), Error> {
    if let Some(pending) = receipt {
        if pending.try_complete()?.is_some() {
            *receipt = None;
        }
    }
    Ok(())
}

/// What the person is told once `picture` was shown: why a switch the host made happened,
/// nothing after a switch this viewer asked for, and what was said before otherwise.
fn tell_of(told: &mut Option<String>, picture: &Picture) {
    let sentence = match picture.reason {
        _ if picture.display.is_none() => words::NONE,
        DisplayReason::DisplayRemoved => words::REMOVED,
        DisplayReason::CaptureFailed => words::NOT_SHOWN,
        DisplayReason::Requested => {
            *told = None;
            return;
        }
        DisplayReason::Start | DisplayReason::GeometryChanged | DisplayReason::Other => return,
    };
    *told = Some(sentence.to_owned());
}
