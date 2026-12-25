//! The RDXI packets a guest's input becomes on a host whose input runs a lease
//! ([`rdx_input::Controller`]), as the Linux X11 desktop's input worker does.
//!
//! The worker's Controller grants a new token every [`HEARTBEAT_INTERVAL`], each for 1.5 s, and
//! revokes the lease, letting go of every key and button held under it, after a second with no
//! packet; a revoke starts a new epoch, and a packet of an earlier epoch or a token that ran out
//! is ignored. So every packet goes under the newest grant the worker published, a new epoch is
//! armed with a Reset first, and [`InputLane::heartbeat`] keeps the lease, but only when its
//! caller asks for one: a key the guest holds stays held while input or heartbeats come within a
//! second of each other. The X11 desktop asks on every one of the session's ticks
//! (`SharedDesktop::tick`, about every 40 ms for the whole of a session whose guest was granted
//! input, whether or not it can ask for a picture), so the lease goes on while the desktop
//! thread does.
//!
//! Pointer input that the worker applies in place (`rdx_x11::InPlace`) is not RDXI and renews
//! no lease, so for it the lane only arms ([`InputLane::arm`]): a Reset when the newest grant's
//! epoch is not armed, and otherwise nothing, without moving the heartbeat clock. A guest's
//! locked drag, which is movement alone, so leaves the heartbeats due, and the ticks keep its
//! lease. An arming that counted as a packet would keep the next heartbeat from ever falling
//! due, and the lease would lapse a second into the drag.
//!
//! Past about a second with neither, as when the desktop thread itself stalls that long, or after
//! the worker refused a packet (`unsent` disarms the lane, and no heartbeat goes until the guest's
//! next input), the lease lapses, and the real X11 input worker does not end as its Controller
//! alone would: it expires itself before the Controller revokes the lease, and until issue #769 is
//! fixed the X11 desktop then goes Failed for good (fault Input), so the host serves no further
//! guest on it until it restarts. The tests here model only the Controller.

use std::time::Duration;

use rdx_input::viewer::{encode, EncodedPacket};
use rdx_input::{Action, Grant, Message, SessionEpoch, HEARTBEAT_INTERVAL};

/// What [`InputLane::arm`] found.
pub(crate) enum Armed {
    /// The lease of the newest grant's epoch was armed already: nothing to send.
    Already,
    /// A new arming, with its Reset to hand the worker first. When it arms a new epoch, the
    /// worker let go of everything the lease held as it revoked the last one, so whatever the
    /// guest holds must be handed over again.
    Now(EncodedPacket),
}

/// One session's input, as packets under the worker's lease. It owns no clock: `now` is any
/// time that never goes back. `take` hands over the grant the worker published since it was
/// last asked, if any (`DesktopHandle::take_grant`).
pub(crate) struct InputLane {
    /// The newest grant taken.
    grant: Option<Grant>,
    /// The epoch a Reset was sent under: the lease this lane holds, if the worker still does.
    armed: Option<SessionEpoch>,
    /// The epoch `sequence` counts in.
    numbered: Option<SessionEpoch>,
    /// The next packet's number in that epoch, from 1 and rising for as long as it lasts, also
    /// when the lane arms it again: the worker ignores a packet numbered no higher than the last
    /// it took in an epoch.
    sequence: u64,
    /// When the last packet was made.
    sent_at: Option<Duration>,
}

impl InputLane {
    pub(crate) fn new() -> Self {
        Self {
            grant: None,
            armed: None,
            numbered: None,
            sequence: 1,
            sent_at: None,
        }
    }

    /// The packets that apply `actions`, in order, under the newest grant: a Reset first when
    /// that grant's epoch is not the one armed. None before the worker granted anything, or if a
    /// packet could not be made.
    pub(crate) fn send(
        &mut self,
        take: impl FnOnce() -> Option<Grant>,
        actions: &[Action],
        now: Duration,
    ) -> Option<Vec<EncodedPacket>> {
        let mut packets = Vec::with_capacity(actions.len() + 1);
        if let Armed::Now(reset) = self.arm(take, now)? {
            packets.push(reset);
        }
        let grant = self.grant?;
        for action in actions {
            packets.push(self.packet(grant, Message::Input(*action))?);
        }
        self.sent_at = Some(now);
        Some(packets)
    }

    /// A heartbeat under the newest grant, once [`HEARTBEAT_INTERVAL`] has passed since the
    /// last packet, while this lane holds a lease. A grant of a new epoch means the worker
    /// revoked the lease: nothing is sent, and the next input arms the new epoch. A lane that
    /// holds no lease takes no grant.
    pub(crate) fn heartbeat(
        &mut self,
        take: impl FnOnce() -> Option<Grant>,
        now: Duration,
    ) -> Option<EncodedPacket> {
        let armed = self.armed?;
        let is_due = self
            .sent_at
            .is_none_or(|at| now.saturating_sub(at) >= HEARTBEAT_INTERVAL);
        if !is_due {
            return None;
        }
        let grant = self.newest(take)?;
        if grant.epoch != armed {
            self.armed = None;
            return None;
        }
        let packet = self.packet(grant, Message::Heartbeat)?;
        self.sent_at = Some(now);
        Some(packet)
    }

    /// Arms the lease under the newest grant for input that the worker applies under it but
    /// that renews nothing, as in-place pointer input does: the Reset when that grant's epoch is
    /// not the one armed, else nothing. Only a Reset counts as a packet for the heartbeat clock,
    /// so input that only arms leaves the next heartbeat due when it was, and the session's
    /// ticks keep the lease while such input goes on alone. None before the worker granted
    /// anything, or if the Reset could not be made.
    pub(crate) fn arm(
        &mut self,
        take: impl FnOnce() -> Option<Grant>,
        now: Duration,
    ) -> Option<Armed> {
        let grant = self.newest(take)?;
        if self.armed == Some(grant.epoch) {
            return Some(Armed::Already);
        }
        if self.numbered != Some(grant.epoch) {
            self.numbered = Some(grant.epoch);
            self.sequence = 1;
        }
        self.armed = Some(grant.epoch);
        let reset = self.packet(grant, Message::Reset)?;
        self.sent_at = Some(now);
        Some(Armed::Now(reset))
    }

    /// The last packets made did not all reach the worker: the next input arms again, since
    /// its Reset may be among them.
    pub(crate) fn unsent(&mut self) {
        self.armed = None;
    }

    fn newest(&mut self, take: impl FnOnce() -> Option<Grant>) -> Option<Grant> {
        if let Some(grant) = take() {
            self.grant = Some(grant);
        }
        self.grant
    }

    fn packet(&mut self, grant: Grant, message: Message) -> Option<EncodedPacket> {
        let packet = encode(grant, self.sequence, message)?;
        self.sequence = self.sequence.checked_add(1)?;
        Some(packet)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, convert::Infallible, rc::Rc};

    use rdx_input::{
        Controller, InputSink, KeyTransition, PhysicalKey, Point, ReceiveOutcome, SessionEpoch,
    };

    use super::*;

    /// What reached the screen: what the guest sent, and what the host let go of itself.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Applied {
        Sent(Action),
        LetGo(Action),
    }

    #[derive(Clone, Default)]
    struct Screen(Rc<RefCell<Vec<Applied>>>);

    impl InputSink for Screen {
        type Error = Infallible;
        fn emit(&mut self, action: Action) -> Result<(), Infallible> {
            self.0.borrow_mut().push(Applied::Sent(action));
            Ok(())
        }
        fn released(&mut self, action: Action) -> Result<(), Infallible> {
            self.0.borrow_mut().push(Applied::LetGo(action));
            Ok(())
        }
    }

    /// The X11 input worker as the lane meets it: a real controller, ticked on simulated time,
    /// whose newest grant waits in one slot that hands it out once (`DesktopHandle::take_grant`).
    struct Worker {
        controller: Controller<Screen>,
        published: Option<Grant>,
        screen: Screen,
        now: Duration,
    }

    /// How often the worker's loop looks in these tests, and the session ticks its desktop.
    const LOOP: Duration = Duration::from_millis(10);
    const TICK: Duration = Duration::from_millis(40);

    impl Worker {
        fn new() -> Self {
            let screen = Screen::default();
            let mut worker = Self {
                controller: Controller::new(SessionEpoch::new(7).unwrap(), screen.clone()),
                published: None,
                screen,
                now: Duration::ZERO,
            };
            worker.tick();
            worker
        }

        fn tick(&mut self) {
            if let Some(grant) = self.controller.tick(self.now).unwrap() {
                self.published = Some(grant);
            }
        }

        fn deliver(
            &mut self,
            packets: impl IntoIterator<Item = EncodedPacket>,
        ) -> Vec<ReceiveOutcome> {
            let now = self.now;
            packets
                .into_iter()
                .map(|packet| self.controller.receive(packet.as_bytes(), now).unwrap())
                .collect()
        }

        /// Runs the worker's loop until `until`, with the session ticking its desktop every 40 ms
        /// when `ticks` says so.
        fn run(&mut self, lane: &mut InputLane, until: Duration, ticks: bool) {
            self.run_with(lane, until, ticks, |_, _| {});
        }

        /// As [`Self::run`], with the desktop doing `each` on every turn of the worker's loop.
        fn run_with(
            &mut self,
            lane: &mut InputLane,
            until: Duration,
            ticks: bool,
            mut each: impl FnMut(&mut Self, &mut InputLane),
        ) {
            while self.now < until {
                self.now += LOOP;
                self.tick();
                each(self, lane);
                if ticks && self.now.as_millis().is_multiple_of(TICK.as_millis()) {
                    let now = self.now;
                    let beat = lane.heartbeat(|| self.published.take(), now);
                    self.deliver(beat);
                }
            }
        }

        fn input(&mut self, lane: &mut InputLane, action: Action) -> Vec<ReceiveOutcome> {
            let now = self.now;
            let packets = lane
                .send(|| self.published.take(), &[action], now)
                .expect("a grant was published");
            self.deliver(packets)
        }

        /// Arms the lane as in-place input does, handing the worker its Reset if it made one:
        /// whether it armed a new epoch, or None before the worker granted anything.
        fn arm(&mut self, lane: &mut InputLane) -> Option<bool> {
            let now = self.now;
            match lane.arm(|| self.published.take(), now)? {
                Armed::Already => Some(false),
                Armed::Now(reset) => {
                    assert_eq!(self.deliver([reset]), [ReceiveOutcome::Applied]);
                    Some(true)
                }
            }
        }

        fn applied(&self) -> Vec<Applied> {
            self.screen.0.borrow().clone()
        }
    }

    fn key(transition: KeyTransition) -> Action {
        Action::Key {
            key: PhysicalKey::new(0x04).unwrap(),
            transition,
        }
    }

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// The defect a Linux guest had: its input took one grant at its first pointer and used it
    /// for good, so once the lease had gone (a second without a packet, or a grant's 1.5 s
    /// life) every packet after was ignored and the guest's input stopped reaching the screen.
    /// Here the lane arms the Controller's new epoch and its input is applied again. This models
    /// the Controller only: under the real X11 input worker a second of silence lapses the lease
    /// and, until #769 is fixed, fails the X11 desktop for good (the module's note).
    #[test]
    fn an_input_after_a_second_of_silence_is_taken_by_the_controller_again() {
        let mut worker = Worker::new();
        let mut lane = InputLane::new();
        worker.run(&mut lane, ms(10), false);
        worker.input(&mut lane, key(KeyTransition::Down));
        worker.input(&mut lane, key(KeyTransition::Up));
        worker.run(&mut lane, ms(2010), false);
        let outcomes = worker.input(&mut lane, key(KeyTransition::Down));
        assert!(
            outcomes
                .iter()
                .all(|outcome| *outcome == ReceiveOutcome::Applied),
            "{outcomes:?}"
        );
        assert_eq!(
            worker.applied(),
            [
                Applied::Sent(key(KeyTransition::Down)),
                Applied::Sent(key(KeyTransition::Up)),
                Applied::Sent(key(KeyTransition::Down)),
            ]
        );
    }

    /// A key the guest holds stays held while the session goes on ticking its desktop, well past
    /// a grant's life, and comes up when the guest lets it go.
    #[test]
    fn a_key_held_through_three_seconds_of_ticks_stays_held() {
        let mut worker = Worker::new();
        let mut lane = InputLane::new();
        worker.run(&mut lane, ms(10), true);
        worker.input(&mut lane, key(KeyTransition::Down));
        worker.run(&mut lane, ms(3010), true);
        assert!(worker.controller.is_armed());
        worker.input(&mut lane, key(KeyTransition::Up));
        assert_eq!(
            worker.applied(),
            [
                Applied::Sent(key(KeyTransition::Down)),
                Applied::Sent(key(KeyTransition::Up)),
            ]
        );
    }

    /// A host that ends the lease itself (its input worker restarted, say) lets go of the held
    /// key and starts a new epoch; the guest's next input is applied under it.
    #[test]
    fn after_a_revoke_the_next_input_is_applied_under_the_new_epoch() {
        let mut worker = Worker::new();
        let mut lane = InputLane::new();
        worker.run(&mut lane, ms(10), true);
        worker.input(&mut lane, key(KeyTransition::Down));
        worker.run(&mut lane, ms(200), true);
        let now = worker.now;
        worker.controller.revoke_lease(now).unwrap();
        worker.tick();
        let outcomes = worker.input(&mut lane, key(KeyTransition::Down));
        assert!(
            outcomes
                .iter()
                .all(|outcome| *outcome == ReceiveOutcome::Applied),
            "{outcomes:?}"
        );
        assert_eq!(
            worker.applied(),
            [
                Applied::Sent(key(KeyTransition::Down)),
                Applied::LetGo(key(KeyTransition::Up)),
                Applied::Sent(key(KeyTransition::Down)),
            ]
        );
    }

    /// Packets the worker's queue refused (a link that was not ready) may hold the Reset that
    /// armed the epoch: the next input arms it again rather than go to a lease never armed. The
    /// Reset and more may have arrived all the same, with only a later packet refused, so the
    /// numbers go on rising in the epoch: a lease armed already ignores the second Reset and
    /// applies the input after it. Numbered from 1 again, the key's up would be ignored and the
    /// key left down.
    #[test]
    fn an_input_after_packets_that_may_not_have_arrived_arms_the_lease_again() {
        use KeyTransition::{Down, Up};
        use ReceiveOutcome::{Applied as Took, Ignored};
        let tap = [key(Down), key(Up)];
        for (batch, arrived, next, outcomes, applied) in [
            (&tap[..1], 0, key(Down), [Took, Took], &tap[..1]),
            (&tap[..], 2, key(Up), [Ignored, Took], &tap[..]),
        ] {
            let mut worker = Worker::new();
            let mut lane = InputLane::new();
            worker.run(&mut lane, ms(10), true);
            let now = worker.now;
            let sent = lane
                .send(|| worker.published.take(), batch, now)
                .expect("a grant was published");
            assert_eq!(sent.len(), batch.len() + 1, "a Reset, then the keys");
            worker.deliver(sent.into_iter().take(arrived));
            lane.unsent();
            assert_eq!(worker.input(&mut lane, next), outcomes, "{arrived} arrived");
            let sent: Vec<_> = applied.iter().copied().map(Applied::Sent).collect();
            assert_eq!(worker.applied(), sent, "{arrived} arrived");
        }
    }

    /// A guest's locked drag is movement only: in-place input, which the worker applies under
    /// the lease but which renews nothing, so each movement only arms the lane. An arming that
    /// finds the lease armed makes no packet and leaves the heartbeat clock alone, so the
    /// session's ticks go on sending heartbeats and the lease lasts the whole drag. Had arming
    /// counted as a packet, as `send(&[])` does, no heartbeat would ever be due and the lease
    /// would lapse a second in, which under the real X11 input worker fails the desktop for good
    /// (#769).
    #[test]
    fn a_movement_only_drag_keeps_the_lease_through_the_ticks() {
        let mut worker = Worker::new();
        let mut lane = InputLane::new();
        worker.run(&mut lane, ms(10), true);
        let aim = Action::Move(Point { x: 100, y: 200 });
        worker.input(&mut lane, aim);
        let mut lapsed_at = None;
        let mut armed_again = 0;
        worker.run_with(&mut lane, ms(3510), true, |worker, lane| {
            if !worker.controller.is_armed() && lapsed_at.is_none() {
                lapsed_at = Some(worker.now);
            }
            if worker.arm(lane) != Some(false) {
                armed_again += 1;
            }
        });
        assert_eq!(lapsed_at, None, "the lease lapsed");
        assert_eq!(armed_again, 0, "the drag armed a new epoch");
        assert_eq!(worker.applied(), [Applied::Sent(aim)]);
    }

    /// The worker lets go of every button at a revoke, so the desktop must hand it the set its
    /// guest holds again: the first arming after a revoke says it armed a new epoch, with the
    /// Reset the Controller takes, and the next finds it armed.
    #[test]
    fn after_a_revoke_arming_arms_the_new_epoch_and_says_so() {
        let mut worker = Worker::new();
        let mut lane = InputLane::new();
        worker.run(&mut lane, ms(10), true);
        worker.input(&mut lane, Action::Move(Point { x: 100, y: 200 }));
        assert_eq!(worker.arm(&mut lane), Some(false));
        let now = worker.now;
        worker.controller.revoke_lease(now).unwrap();
        worker.run(&mut lane, now + ms(100), true);
        assert_eq!(worker.arm(&mut lane), Some(true));
        assert!(worker.controller.is_armed());
        assert_eq!(worker.arm(&mut lane), Some(false));
    }

    /// A desktop thread that takes no tick for over a second, as one stalled inside a call does,
    /// sends no heartbeat, so the Controller's lease runs out and the Controller lets go of the
    /// key the guest held. This models the Controller only: the real X11 input worker expires
    /// itself first, and until #769 is fixed the X11 desktop then fails for good (the module's
    /// note).
    #[test]
    fn a_silence_with_no_heartbeat_lapses_the_controllers_lease() {
        let mut worker = Worker::new();
        let mut lane = InputLane::new();
        worker.run(&mut lane, ms(10), true);
        worker.input(&mut lane, key(KeyTransition::Down));
        worker.run(&mut lane, ms(500), true);
        worker.run(&mut lane, ms(1600), false);
        assert!(!worker.controller.is_armed());
        assert_eq!(
            worker.applied(),
            [
                Applied::Sent(key(KeyTransition::Down)),
                Applied::LetGo(key(KeyTransition::Up)),
            ]
        );
    }
}
