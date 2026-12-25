//! Viewer input lane sender (§10.3): classes, ordering, the latest slot, retransmission, failure, fencing and
//! re-arming. It builds INPUT bodies; the endpoint seals and sends them.

use std::collections::VecDeque;

use crate::consts::*;
use crate::rdxi::{self, InputClass};
use crate::reason::Reason;
use crate::wire::{finish_input, push_input_item, start_input, HostAck};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneState {
    /// Not ready yet (before PRESENTING) or refused by the host.
    Idle,
    Ready,
    Failed,
}

#[derive(Debug, Clone)]
struct Reliable {
    order: u32,
    lane_seq: u32,
    packet: Vec<u8>,
    first_sent: Option<i64>,
    retransmitted: bool,
}

#[derive(Debug, Clone)]
struct Latest {
    order: u32,
    packet: Vec<u8>,
    is_move: bool,
    unsent: bool,
}

/// Why `send` refused a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendRefusal {
    /// Not an RDXI input packet.
    Invalid,
    /// The lane is not ready or its queue is full.
    Limit,
}

/// Snapshot of the viewer input lane's in-flight and queued reliable pressure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputLanePressure {
    pub reliable_in_flight: usize,
    pub reliable_waiting: usize,
    pub srtt_us: u64,
    pub outstanding_cap: usize,
}

/// Events for the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneEvent {
    Failed(Reason),
}

pub(crate) struct LaneSender {
    pub accepted: bool,
    pub state: LaneState,
    pub used: bool,
    order_counter: u32,
    reliable_counter: u32,
    reliable: VecDeque<Reliable>,
    latest: Option<Latest>,
    last_latest_sent: i64,
    latest_due: Option<i64>,
    repeats: Vec<i64>,
    retransmit_at: Option<i64>,
    retransmit_interval: i64,
    last_progress: i64,
    acked_lane_seq: u32,
    held: VecDeque<(u32, Vec<u8>)>,
    pub fenced: bool,
    input_last_order: u32,
    lane_off_at: Option<i64>,
    pub rearms: u32,
    rearm_pending: bool,
    srtt: Option<f64>,
    rtt_var: Option<f64>,
    pub items_sent: u64,
    pub retransmits: u64,
    pub acked: u64,
    /// Tests: tag reliable items as latest, which the host must reject (§10.4).
    #[cfg(test)]
    pub mislabel: bool,
}

impl LaneSender {
    pub fn new(accepted: bool) -> Self {
        Self {
            accepted,
            state: LaneState::Idle,
            used: false,
            order_counter: 0,
            reliable_counter: 0,
            reliable: VecDeque::new(),
            latest: None,
            last_latest_sent: i64::MIN / 2,
            latest_due: None,
            repeats: Vec::new(),
            retransmit_at: None,
            retransmit_interval: INPUT_RETRANSMIT_MIN,
            last_progress: 0,
            acked_lane_seq: 0,
            held: VecDeque::new(),
            fenced: false,
            input_last_order: 0,
            lane_off_at: None,
            rearms: 0,
            rearm_pending: false,
            srtt: None,
            rtt_var: None,
            items_sent: 0,
            retransmits: 0,
            acked: 0,
            #[cfg(test)]
            mislabel: false,
        }
    }

    pub fn input_srtt_us(&self) -> Option<i64> {
        self.srtt.map(|srtt| srtt as i64)
    }

    fn input_rtt_var_us(&self) -> Option<i64> {
        self.rtt_var.map(|var| var as i64)
    }

    pub fn pressure(&self) -> InputLanePressure {
        InputLanePressure {
            reliable_in_flight: self.outstanding(),
            reliable_waiting: self.waiting(),
            srtt_us: self.input_srtt_us().unwrap_or(0).max(0) as u64,
            outstanding_cap: INPUT_OUTSTANDING,
        }
    }

    /// PRESENTING with the lane accepted: INPUT ready. Returns whether the lane became ready.
    pub fn make_ready(&mut self, now: i64) -> bool {
        if !self.accepted || self.state != LaneState::Idle {
            return false;
        }
        self.state = LaneState::Ready;
        self.used = true;
        self.last_progress = now;
        true
    }

    fn outstanding(&self) -> usize {
        self.reliable
            .iter()
            .take(INPUT_OUTSTANDING)
            .filter(|item| item.first_sent.is_some())
            .count()
    }

    fn waiting(&self) -> usize {
        self.reliable
            .iter()
            .filter(|item| item.first_sent.is_none())
            .count()
    }

    fn includable_latest_order(&self) -> Option<u32> {
        let left_out_order = self.reliable.get(INPUT_OUTSTANDING).map(|item| item.order);
        self.latest
            .as_ref()
            .map(|latest| latest.order)
            .filter(|order| left_out_order.is_none_or(|left_out| left_out > *order))
    }

    fn can_include_latest(&self) -> bool {
        self.includable_latest_order().is_some()
    }

    /// One RDXI packet from the caller. Ok(Some(body)) when a datagram goes out at once.
    pub fn send(
        &mut self,
        now: i64,
        packet: &[u8],
        srtt: Option<i64>,
        rtt_var: Option<i64>,
    ) -> Result<Option<Vec<u8>>, SendRefusal> {
        let class = rdxi::input_class(packet).ok_or(SendRefusal::Invalid)?;
        if self.state != LaneState::Ready {
            return Err(SendRefusal::Limit);
        }
        if class == InputClass::Reliable && self.waiting() >= INPUT_WAITING {
            return Err(SendRefusal::Limit);
        }
        self.order_counter = self.order_counter.wrapping_add(1).max(1);
        let order = self.order_counter;
        match class {
            InputClass::Reliable => {
                if self.reliable.is_empty() {
                    // The stall rule counts time without progress while items are outstanding (§10.3), and
                    // none was: a lane that only idled since its last acknowledgement has not stalled.
                    self.last_progress = now;
                }
                self.reliable_counter += 1;
                self.reliable.push_back(Reliable {
                    order,
                    lane_seq: self.reliable_counter,
                    packet: packet.to_vec(),
                    first_sent: None,
                    retransmitted: false,
                });
                if self.has_unsent() {
                    Ok(self.datagram(now, false, srtt, rtt_var))
                } else {
                    Ok(None)
                }
            }
            InputClass::Latest => {
                let is_move = rdxi::message_type(packet) == rdxi::TYPE_MOVE;
                let keeps_move = !is_move
                    && self
                        .latest
                        .as_ref()
                        .is_some_and(|slot| slot.is_move && slot.unsent);
                if !keeps_move {
                    self.latest = Some(Latest {
                        order,
                        packet: packet.to_vec(),
                        is_move,
                        unsent: true,
                    });
                }
                if is_move {
                    self.repeats = POINTER_REPEATS.iter().map(|delay| now + delay).collect();
                }
                if !self.can_include_latest() {
                    Ok(None)
                } else if now - self.last_latest_sent >= POINTER_INTERVAL {
                    Ok(self.datagram(now, false, srtt, rtt_var))
                } else {
                    self.latest_due = Some(self.last_latest_sent + POINTER_INTERVAL);
                    Ok(None)
                }
            }
        }
    }

    /// Builds an INPUT body: outstanding reliable items (the oldest 16) and the latest item when no reliable item
    /// with a smaller order is left out (§10.3). Items stay strictly ascending by order (§5.13): the latest item sits
    /// at its own order, before any newer reliable item, so a Move keeps its place ahead of the click that follows it.
    fn datagram(
        &mut self,
        now: i64,
        retransmit: bool,
        srtt: Option<i64>,
        rtt_var: Option<i64>,
    ) -> Option<Vec<u8>> {
        let mut body = Vec::with_capacity(INPUT_BODY_MAX);
        start_input(&mut body);
        let mut count = 0;
        let mut latest_order = self.includable_latest_order();
        for index in 0..self.reliable.len().min(INPUT_OUTSTANDING) {
            if latest_order.is_some_and(|order| order < self.reliable[index].order) {
                latest_order = None;
                count += self.push_latest(&mut body, now);
            }
            self.push_reliable(&mut body, index, now, retransmit);
            count += 1;
        }
        if latest_order.is_some() {
            count += self.push_latest(&mut body, now);
        }
        if count == 0 {
            return None;
        }
        finish_input(&mut body, count);
        if self.outstanding() > 0 && (self.retransmit_at.is_none() || retransmit) {
            if !retransmit {
                self.retransmit_interval = self.base_interval(srtt, rtt_var);
            }
            self.retransmit_at = Some(now + self.retransmit_interval);
        }
        Some(body)
    }

    fn push_reliable(&mut self, body: &mut Vec<u8>, index: usize, now: i64, retransmit: bool) {
        #[cfg(test)]
        let mislabel = self.mislabel;
        #[cfg(not(test))]
        let mislabel = false;
        let item = &mut self.reliable[index];
        let (class, lane_seq) = if mislabel {
            (InputClass::Latest, 0)
        } else {
            (InputClass::Reliable, item.lane_seq)
        };
        push_input_item(body, class, item.order, lane_seq, &item.packet);
        if item.first_sent.is_none() {
            item.first_sent = Some(now);
            self.items_sent += 1;
        } else if retransmit {
            item.retransmitted = true;
        }
    }

    /// Appends the latest item; returns the item count added.
    fn push_latest(&mut self, body: &mut Vec<u8>, now: i64) -> usize {
        let Some(latest) = self.latest.as_mut() else {
            return 0;
        };
        push_input_item(body, InputClass::Latest, latest.order, 0, &latest.packet);
        if latest.unsent {
            latest.unsent = false;
            self.items_sent += 1;
        }
        self.last_latest_sent = now;
        self.latest_due = None;
        1
    }

    /// Jitter-aware RFC 6298 base RTO: `(srtt + 4 * rtt_var).max(1.5 * srtt)`, clamped to
    /// `[INPUT_RETRANSMIT_MIN, INPUT_RETRANSMIT_MAX]` so LAN stays fast (3 ms) while high-RTT or
    /// jittery links avoid premature retries and backoff inversion.
    fn base_interval(&self, srtt: Option<i64>, rtt_var: Option<i64>) -> i64 {
        let (srtt, rtt_var) = match srtt {
            Some(s) => (s.max(0), rtt_var.unwrap_or(0).max(0)),
            None => match self.input_srtt_us() {
                Some(s) => (s.max(0), self.input_rtt_var_us().unwrap_or(0).max(0)),
                None => return INPUT_RETRANSMIT_MIN,
            },
        };
        let rfc6298 = srtt.saturating_add(rtt_var.saturating_mul(4));
        let scaled = srtt.saturating_mul(3) / 2;
        rfc6298
            .max(scaled)
            .clamp(INPUT_RETRANSMIT_MIN, INPUT_RETRANSMIT_MAX)
    }

    /// HOST_ACK (§10.3).
    pub fn on_ack(&mut self, now: i64, ack: &HostAck, srtt: Option<i64>, rtt_var: Option<i64>) {
        let before = self.reliable.len();
        let mut newest_sample = None;
        while self
            .reliable
            .front()
            .is_some_and(|item| item.lane_seq <= ack.acked_lane_seq)
        {
            let item = self.reliable.pop_front().expect("front");
            if let (Some(sent), false) = (item.first_sent, item.retransmitted) {
                newest_sample = Some(now - sent);
            }
        }
        let acked = before - self.reliable.len();
        self.acked += acked as u64;
        if let Some(sample) = newest_sample {
            let sample = sample.max(0) as f64;
            match self.srtt {
                Some(srtt) => {
                    let diff = (sample - srtt).abs();
                    let var = self.rtt_var.unwrap_or(srtt / 2.0);
                    self.rtt_var = Some(0.75 * var + 0.25 * diff);
                    self.srtt = Some(srtt + (sample - srtt) / 8.0);
                }
                None => {
                    self.srtt = Some(sample);
                    self.rtt_var = Some(sample / 2.0);
                }
            }
        }
        let latest_acked = self
            .latest
            .as_ref()
            .is_some_and(|latest| latest.order <= ack.acked_order);
        if latest_acked {
            self.latest = None;
            self.repeats.clear();
        }
        if acked > 0 || latest_acked || ack.acked_lane_seq > self.acked_lane_seq {
            self.last_progress = now;
            self.retransmit_interval = self.base_interval(srtt, rtt_var);
            self.retransmit_at = (self.outstanding() > 0).then(|| now + self.retransmit_interval);
        }
        self.acked_lane_seq = self.acked_lane_seq.max(ack.acked_lane_seq);
    }

    /// After an ack freed outstanding slots, waiting items go out.
    pub fn has_unsent(&self) -> bool {
        self.state == LaneState::Ready
            && (self
                .reliable
                .iter()
                .take(INPUT_OUTSTANDING)
                .any(|item| item.first_sent.is_none())
                || self.latest.as_ref().is_some_and(|latest| {
                    latest.unsent && self.latest_due.is_none() && self.can_include_latest()
                }))
    }

    pub fn flush(&mut self, now: i64, srtt: Option<i64>, rtt_var: Option<i64>) -> Option<Vec<u8>> {
        self.datagram(now, false, srtt, rtt_var)
    }

    pub fn next_deadline(&self) -> Option<i64> {
        if self.state != LaneState::Ready {
            return self.rearm_due();
        }
        let mut next = [
            self.latest_due,
            self.retransmit_at,
            self.repeats.iter().copied().min(),
        ]
        .into_iter()
        .flatten()
        .min();
        if self.outstanding() > 0 {
            let fail_at = self.last_progress + INPUT_LANE_FAIL;
            next = Some(next.map_or(fail_at, |at| at.min(fail_at)));
        }
        next
    }

    fn rearm_due(&self) -> Option<i64> {
        (self.state == LaneState::Failed && !self.rearm_pending && self.rearms < INPUT_REARMS)
            .then_some(self.lane_off_at)
            .flatten()
            .map(|at| at + INPUT_REARM_DELAY)
    }

    /// Timers: the latest boundary, pointer repeats, retransmission and the stall rule. Returns a body to send and
    /// whether it is a retransmission (which yields first to the send cap), or a failure.
    pub fn on_timer(
        &mut self,
        now: i64,
        srtt: Option<i64>,
        rtt_var: Option<i64>,
    ) -> Result<Option<(Vec<u8>, bool)>, LaneEvent> {
        if self.state != LaneState::Ready {
            return Ok(None);
        }
        if self.outstanding() > 0 && now - self.last_progress >= INPUT_LANE_FAIL {
            return Err(LaneEvent::Failed(Reason::InputStalled));
        }
        if self.retransmit_at.is_some_and(|at| now >= at) {
            self.retransmits += 1;
            let base = self.base_interval(srtt, rtt_var);
            self.retransmit_interval = self
                .retransmit_interval
                .max(base)
                .saturating_mul(2)
                .clamp(base, INPUT_RETRANSMIT_MAX);
            let body = self.datagram(now, true, srtt, rtt_var);
            return Ok(body.map(|body| (body, true)));
        }
        let repeat_due = self.repeats.iter().any(|at| now >= *at);
        if repeat_due {
            self.repeats.retain(|at| now < *at);
        }
        let boundary_due = self.latest_due.is_some_and(|at| now >= at);
        if boundary_due {
            self.latest_due = None;
        }
        if (boundary_due || repeat_due) && self.can_include_latest() {
            return Ok(self
                .datagram(now, false, srtt, rtt_var)
                .map(|body| (body, false)));
        }
        Ok(None)
    }

    /// The lane fails: no INPUT any more; unacknowledged reliable items are held for replay (§10.3).
    pub fn fail(&mut self) -> bool {
        if self.state != LaneState::Ready {
            return false;
        }
        self.state = LaneState::Failed;
        self.hold();
        true
    }

    fn hold(&mut self) {
        for item in self.reliable.drain(..) {
            self.held.push_back((item.order, item.packet));
        }
        self.latest = None;
        self.latest_due = None;
        self.repeats.clear();
        self.retransmit_at = None;
    }

    /// The attempt ended: the lane stops without its own failure event.
    pub fn stop(&mut self) {
        if self.state == LaneState::Ready {
            self.state = LaneState::Failed;
        }
        self.hold();
        self.rearm_pending = true;
    }

    /// Version 2: drops what `stop` held. Its attempt's unacknowledged input is replayed nowhere.
    pub fn discard_held(&mut self) {
        self.held.clear();
    }

    /// DM_HOST_STATE input_lane_off or stopped: the host's final order; take_unacked is now exact.
    pub fn fence(&mut self, now: i64, input_last_order: u32) {
        self.fenced = true;
        self.input_last_order = input_last_order;
        self.lane_off_at = Some(now);
        self.held.retain(|(order, _)| *order > input_last_order);
    }

    pub fn take_unacked(&mut self) -> Option<Option<(u32, Vec<u8>)>> {
        if !self.fenced {
            return None;
        }
        Some(self.held.pop_front())
    }

    pub fn untake(&mut self, order: u32, packet: Vec<u8>) {
        self.held.push_front((order, packet));
    }

    /// Re-arm due (§10.3): the endpoint queues DM_STATE input_lane_on.
    pub fn rearm_now(&mut self, now: i64) -> bool {
        if self.rearm_due().is_some_and(|at| now >= at) {
            self.rearms += 1;
            self.rearm_pending = true;
            return true;
        }
        false
    }

    /// DM_HOST_STATE input_lane_on after a re-arm: lane_seq restarts at 1, order continues.
    pub fn rearmed(&mut self, now: i64) -> bool {
        if !self.rearm_pending || self.state != LaneState::Failed {
            return false;
        }
        self.rearm_pending = false;
        self.state = LaneState::Ready;
        self.reliable_counter = 0;
        self.acked_lane_seq = 0;
        self.held.clear();
        self.fenced = false;
        self.last_progress = now;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::decode_input;

    fn ack(acked_lane_seq: u32, acked_order: u32) -> HostAck {
        HostAck {
            acked_lane_seq,
            acked_order,
            host_recv_us: 0,
            last_sent_frame_id: 0,
            backpressure: false,
        }
    }

    fn ready() -> LaneSender {
        let mut lane = LaneSender::new(true);
        assert!(lane.make_ready(0));
        lane
    }

    #[test]
    fn reliable_items_go_out_at_once_with_orders_and_lane_seqs() {
        let mut lane = ready();
        let body = lane
            .send(0, &rdxi::packet(6, 1), None, None)
            .unwrap()
            .unwrap();
        let items = decode_input(&body).unwrap();
        assert_eq!((items[0].order, items[0].lane_seq), (1, 1));
        let body = lane
            .send(1, &rdxi::packet(5, 1), None, None)
            .unwrap()
            .unwrap();
        let items = decode_input(&body).unwrap();
        assert_eq!(items.len(), 2, "every outstanding item");
        assert_eq!((items[1].order, items[1].lane_seq), (2, 2));
        lane.on_ack(2, &ack(2, 2), None, None);
        assert_eq!(lane.acked, 2);
        assert_eq!(lane.next_deadline(), None);
    }

    #[test]
    fn latest_items_are_paced_and_repeated() {
        let mut lane = ready();
        assert!(lane
            .send(0, &rdxi::packet(4, 1), None, None)
            .unwrap()
            .is_some());
        assert!(
            lane.send(500, &rdxi::packet(4, 2), None, None)
                .unwrap()
                .is_none(),
            "within 2 ms"
        );
        assert_eq!(lane.next_deadline(), Some(2000));
        let (body, retransmit) = lane.on_timer(2000, None, None).unwrap().unwrap();
        assert!(!retransmit);
        let items = decode_input(&body).unwrap();
        assert_eq!(items[0].order, 2, "only the newest");
        assert!(lane.on_timer(3000, None, None).unwrap().is_none());
        assert!(
            lane.on_timer(4500, None, None).unwrap().is_some(),
            "+4 ms repeat after the last Move"
        );
        assert!(
            lane.on_timer(16_500, None, None).unwrap().is_some(),
            "+16 ms repeat"
        );
        assert!(lane.on_timer(40_000, None, None).unwrap().is_none());
    }

    #[test]
    fn heartbeat_does_not_replace_an_unsent_move() {
        let mut lane = ready();
        lane.send(0, &rdxi::packet(4, 1), None, None).unwrap();
        lane.send(100, &rdxi::packet(4, 2), None, None).unwrap();
        lane.send(200, &rdxi::packet(2, 0), None, None).unwrap();
        let (body, _) = lane.on_timer(2000, None, None).unwrap().unwrap();
        let items = decode_input(&body).unwrap();
        assert_eq!(items[0].packet[5], 4, "the unsent Move stays");
    }

    #[test]
    fn a_latest_item_sits_at_its_order_among_newer_reliable_items() {
        let mut lane = ready();
        lane.send(0, &rdxi::packet(4, 1), None, None).unwrap();
        // The Move is still unacknowledged when the click follows it.
        let body = lane
            .send(500, &rdxi::packet(5, 2), None, None)
            .unwrap()
            .unwrap();
        let items = decode_input(&body).expect("orders ascend");
        let orders: Vec<(u32, u8)> = items
            .iter()
            .map(|item| (item.order, item.packet[5]))
            .collect();
        assert_eq!(
            orders,
            [(1, 4), (2, 5)],
            "the Move keeps its place before the click"
        );
        let (retransmit, _) = lane.on_timer(3500, None, None).unwrap().unwrap();
        assert!(decode_input(&retransmit).is_some(), "retransmission");
        let (repeat, _) = lane.on_timer(4000, None, None).unwrap().unwrap();
        assert!(decode_input(&repeat).is_some(), "+4 ms repeat");
    }

    /// Every body the sender builds parses on the host (§5.13) for any mix of classes, acknowledgements and timers.
    #[test]
    fn every_body_parses_with_mixed_classes_acks_and_timers() {
        let mut rng = crate::rng::Rng::from_env("lane_bodies");
        for _ in 0..200 {
            let mut lane = ready();
            let (mut now, mut forwarded_order, mut forwarded_seq) = (0i64, 0u32, 0u32);
            for _ in 0..400 {
                now += rng.below(3000) as i64;
                let body = match rng.below(4) {
                    0 | 1 => {
                        let message_type = [2, 4, 4, 1, 3, 5, 6, 7][rng.below(8)];
                        lane.send(now, &rdxi::packet(message_type, 0), None, None)
                            .ok()
                            .flatten()
                    }
                    2 => lane
                        .on_timer(now, None, None)
                        .ok()
                        .flatten()
                        .map(|(body, _)| body),
                    _ => {
                        lane.on_ack(now, &ack(forwarded_seq, forwarded_order), None, None);
                        lane.has_unsent()
                            .then(|| lane.flush(now, None, None))
                            .flatten()
                    }
                };
                let Some(body) = body else { continue };
                let items = decode_input(&body).expect("a body the host parses");
                if rng.chance(0.3) {
                    continue;
                }
                // A host that received this body acknowledges its prefix up to the first reliable gap.
                for item in items {
                    if item.order <= forwarded_order {
                        continue;
                    }
                    if item.class == InputClass::Reliable {
                        if item.lane_seq != forwarded_seq + 1 {
                            break;
                        }
                        forwarded_seq += 1;
                    }
                    forwarded_order = item.order;
                }
            }
        }
    }

    #[test]
    fn retransmission_doubles_and_the_lane_fails_after_a_second() {
        let mut lane = ready();
        lane.send(0, &rdxi::packet(6, 1), None, None).unwrap();
        assert_eq!(lane.next_deadline(), Some(3000));
        let mut now = 3000;
        let mut intervals = Vec::new();
        loop {
            match lane.on_timer(now, None, None) {
                Ok(Some((_, true))) => {}
                Ok(_) => {}
                Err(event) => {
                    assert_eq!(event, LaneEvent::Failed(Reason::InputStalled));
                    break;
                }
            }
            let next = lane.next_deadline().unwrap();
            intervals.push(next - now);
            now = next;
        }
        assert_eq!(now, INPUT_LANE_FAIL);
        assert_eq!(
            &intervals[..8],
            &[6000, 12_000, 24_000, 48_000, 96_000, 192_000, 384_000, 500_000]
        );
        assert!(lane.fail());
        lane.fence(now, 0);
        assert_eq!(lane.take_unacked(), Some(Some((1, rdxi::packet(6, 1)))));
        assert_eq!(lane.take_unacked(), Some(None));
    }

    #[test]
    fn queue_limit_and_fence_are_exact() {
        let mut lane = ready();
        for _ in 0..16 {
            lane.send(0, &rdxi::packet(6, 0), None, None).unwrap();
        }
        for _ in 0..64 {
            assert_eq!(lane.send(0, &rdxi::packet(6, 0), None, None), Ok(None));
        }
        assert_eq!(
            lane.send(0, &rdxi::packet(6, 0), None, None),
            Err(SendRefusal::Limit)
        );
        assert_eq!(
            lane.send(0, &[1, 2, 3], None, None),
            Err(SendRefusal::Invalid)
        );
        assert_eq!(lane.take_unacked(), None, "INVALID_STATE before FENCED");
        lane.on_ack(10, &ack(10, 10), None, None);
        assert!(lane.has_unsent());
        let body = lane.flush(10, None, None).unwrap();
        assert_eq!(decode_input(&body).unwrap().len(), 16);
        lane.fail();
        lane.fence(20, 40);
        let mut orders = Vec::new();
        while let Some(Some((order, _))) = lane.take_unacked() {
            orders.push(order);
        }
        assert_eq!(
            orders,
            (41..=80).collect::<Vec<_>>(),
            "held items above input_last_order, oldest first"
        );
    }

    /// Item #1: pushing a reliable item (or a blocked Latest item) that lands beyond the active
    /// INPUT_OUTSTANDING window must not re-emit a redundant 16-item datagram carrying zero new
    /// items, and `pressure()` accurately reports in-flight, waiting, and srtt counts.
    #[test]
    fn reliable_items_beyond_outstanding_window_do_not_resend_full_window() {
        let mut lane = ready();
        for _ in 0..INPUT_OUTSTANDING {
            assert!(lane
                .send(0, &rdxi::packet(6, 0), None, None)
                .unwrap()
                .is_some());
        }
        for _ in 0..8 {
            assert_eq!(
                lane.send(100, &rdxi::packet(6, 0), None, None).unwrap(),
                None,
                "waiting item beyond INPUT_OUTSTANDING must not emit redundant datagram"
            );
        }
        // A Latest Move queued behind waiting reliable items must also not re-emit the 16-item window.
        assert_eq!(
            lane.send(5_000, &rdxi::packet(4, 1), None, None).unwrap(),
            None
        );
        assert_eq!(
            lane.pressure(),
            InputLanePressure {
                reliable_in_flight: INPUT_OUTSTANDING,
                reliable_waiting: 8,
                srtt_us: 0,
                outstanding_cap: INPUT_OUTSTANDING,
            }
        );
        // Once ACKs open active window slots, flush emits the promoted waiting items in order and
        // updates input srtt in pressure().
        lane.on_ack(5_000, &ack(4, 4), None, None);
        assert!(lane.has_unsent());
        let body = lane.flush(5_000, None, None).unwrap();
        let items = decode_input(&body).unwrap();
        assert_eq!(items.len(), INPUT_OUTSTANDING);
        assert_eq!(items.first().unwrap().lane_seq, 5);
        assert_eq!(items.last().unwrap().lane_seq, 20);
        assert_eq!(
            lane.pressure(),
            InputLanePressure {
                reliable_in_flight: INPUT_OUTSTANDING,
                reliable_waiting: 4,
                srtt_us: 5_000,
                outstanding_cap: INPUT_OUTSTANDING,
            }
        );
        // Draining the remaining waiting items delivers the held Latest Move alongside them.
        lane.on_ack(10_000, &ack(12, 12), None, None);
        assert!(lane.has_unsent());
        let body = lane.flush(10_000, None, None).unwrap();
        let items = decode_input(&body).unwrap();
        assert_eq!(items.last().unwrap().class, InputClass::Latest);
    }

    /// Item #9: high-RTT input retransmit backoff must never invert/shrink below base_interval
    /// (previously `(270 ms * 2).min(50 ms)` shrank backoff from 270 ms down to 50 ms), and high
    /// RTT variance expands the initial RFC 6298 RTO (`srtt + 4 * rtt_var`).
    #[test]
    fn high_rtt_retransmit_backoff_never_shrinks_below_base_interval() {
        let mut lane = ready();
        let srtt = Some(180 * MS);
        let rtt_var = Some(20 * MS);
        assert!(lane
            .send(0, &rdxi::packet(6, 1), srtt, rtt_var)
            .unwrap()
            .is_some());
        let first_due = lane.next_deadline().expect("retransmit deadline");
        assert_eq!(
            first_due,
            270 * MS,
            "180 ms srtt + 20 ms var -> max(260 ms, 270 ms) = 270 ms"
        );
        let (_, retransmit) = lane.on_timer(first_due, srtt, rtt_var).unwrap().unwrap();
        assert!(retransmit);
        let second_due = lane.next_deadline().expect("second retransmit deadline");
        let second_gap = second_due - first_due;
        assert_eq!(
            second_gap, INPUT_RETRANSMIT_MAX,
            "backoff doubles to 500 ms ceiling and never shrinks below {first_due} us"
        );

        // Jitter-dominated path: 40 ms srtt + 25 ms rtt_var -> 40 + 100 = 140 ms (not 60 ms).
        let mut jittery = ready();
        let (j_srtt, j_var) = (Some(40 * MS), Some(25 * MS));
        jittery
            .send(0, &rdxi::packet(6, 1), j_srtt, j_var)
            .unwrap()
            .unwrap();
        assert_eq!(jittery.next_deadline(), Some(140 * MS));
        let (_, retransmit) = jittery.on_timer(140 * MS, j_srtt, j_var).unwrap().unwrap();
        assert!(retransmit);
        assert_eq!(jittery.next_deadline(), Some(140 * MS + 280 * MS));
        let (_, retransmit) = jittery.on_timer(420 * MS, j_srtt, j_var).unwrap().unwrap();
        assert!(retransmit);
        assert_eq!(
            jittery.next_deadline(),
            Some(420 * MS + INPUT_RETRANSMIT_MAX)
        );
    }

    #[test]
    fn rearm_after_five_seconds_at_most_three_times() {
        let mut lane = ready();
        let mut now = 0;
        for round in 0..4 {
            lane.send(now, &rdxi::packet(6, 0), None, None).unwrap();
            assert!(lane.fail());
            lane.fence(now, 0);
            assert!(!lane.rearm_now(now + INPUT_REARM_DELAY - 1));
            now += INPUT_REARM_DELAY;
            if round < 3 {
                assert!(lane.rearm_now(now));
                assert!(lane.rearmed(now));
                let body = lane
                    .send(now, &rdxi::packet(6, 0), None, None)
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    decode_input(&body).unwrap()[0].lane_seq,
                    1,
                    "lane_seq restarts at 1"
                );
                lane.on_ack(now, &ack(1, u32::MAX), None, None);
            } else {
                assert!(!lane.rearm_now(now), "no fourth re-arm");
            }
        }
    }
}
