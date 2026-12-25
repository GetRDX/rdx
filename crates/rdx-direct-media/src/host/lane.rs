//! Host input lane receiver (§10.4). The engine's lock is the lane lock: every forward call runs under it, so once
//! `stop` returns no forward call is running or will start, and `last_order` is final.

use crate::rdxi::{self, InputClass};
use crate::wire::InputItem;

use super::HostInputSink;

#[derive(Debug, Default)]
pub(crate) struct LaneReceiver {
    pub accepted: bool,
    pub on: bool,
    next_lane_seq: u32,
    last_order: u32,
}

/// The outcome of one INPUT datagram.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LaneResult {
    pub forwarded: u32,
    pub backpressure: bool,
    /// Whether the acknowledgement state moved.
    pub advanced: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ClassMismatch;

impl LaneReceiver {
    pub fn new(accepted: bool) -> Self {
        Self {
            accepted,
            on: accepted,
            next_lane_seq: 1,
            last_order: 0,
        }
    }

    pub fn acked_lane_seq(&self) -> u32 {
        self.next_lane_seq - 1
    }

    pub fn last_order(&self) -> u32 {
        self.last_order
    }

    pub fn process(
        &mut self,
        items: &[InputItem<'_>],
        sink: &dyn HostInputSink,
    ) -> Result<LaneResult, ClassMismatch> {
        let mut result = LaneResult::default();
        if !self.on {
            return Ok(result);
        }
        for item in items {
            if item.order <= self.last_order {
                continue;
            }
            if rdxi::input_class(item.packet) != Some(item.class) {
                return Err(ClassMismatch);
            }
            if item.class == InputClass::Reliable && item.lane_seq != self.next_lane_seq {
                break;
            }
            if !sink.forward(item.packet, item.class == InputClass::Latest) {
                result.backpressure = true;
                break;
            }
            self.last_order = item.order;
            if item.class == InputClass::Reliable {
                self.next_lane_seq += 1;
            }
            result.forwarded += 1;
            result.advanced = true;
        }
        Ok(result)
    }

    /// Stops the lane; the returned order is final.
    pub fn stop(&mut self) -> u32 {
        self.on = false;
        self.last_order
    }

    /// DM_STATE input_lane_on while accepted and off: lane_seq restarts at 1, order continues.
    pub fn rearm(&mut self) -> bool {
        if !self.accepted || self.on {
            return false;
        }
        self.next_lane_seq = 1;
        self.on = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sink {
        forwarded: Mutex<Vec<(Vec<u8>, bool)>>,
        limit: usize,
    }

    impl HostInputSink for Sink {
        fn forward(&self, rdxi: &[u8], latest: bool) -> bool {
            let mut forwarded = self.forwarded.lock().unwrap();
            if forwarded.len() >= self.limit {
                return false;
            }
            forwarded.push((rdxi.to_vec(), latest));
            true
        }
    }

    fn item(class: InputClass, order: u32, lane_seq: u32, packet: &[u8]) -> InputItem<'_> {
        InputItem {
            class,
            order,
            lane_seq,
            packet,
        }
    }

    #[test]
    fn forwards_in_order_and_skips_duplicates() {
        let sink = Sink {
            limit: 100,
            ..Default::default()
        };
        let key = rdxi::packet(6, 0);
        let moved = rdxi::packet(4, 0);
        let mut lane = LaneReceiver::new(true);
        let items = [
            item(InputClass::Reliable, 1, 1, &key),
            item(InputClass::Reliable, 2, 2, &key),
            item(InputClass::Latest, 3, 0, &moved),
        ];
        let result = lane.process(&items, &sink).unwrap();
        assert_eq!(
            result,
            LaneResult {
                forwarded: 3,
                backpressure: false,
                advanced: true
            }
        );
        assert_eq!(lane.acked_lane_seq(), 2);
        assert_eq!(lane.last_order(), 3);
        let again = lane.process(&items, &sink).unwrap();
        assert_eq!(again.forwarded, 0, "duplicates are skipped");
        assert_eq!(sink.forwarded.lock().unwrap().len(), 3);
        assert!(sink.forwarded.lock().unwrap()[2].1, "Move is latest");
    }

    #[test]
    fn a_gap_stops_the_datagram_and_backpressure_is_reported() {
        let sink = Sink {
            limit: 1,
            ..Default::default()
        };
        let key = rdxi::packet(6, 0);
        let mut lane = LaneReceiver::new(true);
        let gap = [item(InputClass::Reliable, 2, 2, &key)];
        assert_eq!(lane.process(&gap, &sink).unwrap().forwarded, 0);
        let items = [
            item(InputClass::Reliable, 1, 1, &key),
            item(InputClass::Reliable, 2, 2, &key),
        ];
        let result = lane.process(&items, &sink).unwrap();
        assert_eq!(result.forwarded, 1);
        assert!(result.backpressure);
        assert_eq!(lane.acked_lane_seq(), 1);
    }

    #[test]
    fn class_mismatch_fails() {
        let sink = Sink {
            limit: 10,
            ..Default::default()
        };
        let key_up = rdxi::packet(6, 0);
        let mut lane = LaneReceiver::new(true);
        assert_eq!(
            lane.process(&[item(InputClass::Latest, 1, 0, &key_up)], &sink),
            Err(ClassMismatch)
        );
        let mut bad_frame = rdxi::packet(6, 0);
        bad_frame[0] = b'X';
        assert_eq!(
            lane.process(&[item(InputClass::Reliable, 1, 1, &bad_frame)], &sink),
            Err(ClassMismatch)
        );
    }

    #[test]
    fn stop_is_final_and_rearm_restarts_lane_seq() {
        let sink = Sink {
            limit: 10,
            ..Default::default()
        };
        let key = rdxi::packet(6, 0);
        let mut lane = LaneReceiver::new(true);
        lane.process(&[item(InputClass::Reliable, 1, 1, &key)], &sink)
            .unwrap();
        assert_eq!(lane.stop(), 1);
        assert_eq!(
            lane.process(&[item(InputClass::Reliable, 2, 2, &key)], &sink)
                .unwrap()
                .forwarded,
            0
        );
        assert!(lane.rearm());
        assert!(!lane.rearm());
        assert_eq!(
            lane.process(&[item(InputClass::Reliable, 3, 1, &key)], &sink)
                .unwrap()
                .forwarded,
            1
        );
        assert_eq!(lane.last_order(), 3);
        let mut refused = LaneReceiver::new(false);
        assert!(!refused.on);
        assert!(!refused.rearm());
    }
}
