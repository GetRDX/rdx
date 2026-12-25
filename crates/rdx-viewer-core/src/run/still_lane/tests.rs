//! The lane's own rules, by the core's clock, where the end-to-end tests (`tests::stills`)
//! cannot reach: the deadline, a cancel of another operation or of a request not yet written,
//! a display of 0, and a lane let go of. The host's messages are the session crate's `StillHost`'s; where the lane gives the
//! session a message, the test takes it as the session's write would.

use super::*;
use crate::facade::{Still, StillSink};
use rdx_session::still::{StillHost, Take};
use std::sync::{Arc, Condvar, Mutex};

/// Every outcome a call heard.
#[derive(Default)]
struct Heard {
    outcomes: Mutex<Vec<Result<Vec<Still>, StillError>>>,
    arrived: Condvar,
}

impl StillSink for Heard {
    fn outcome(&self, outcome: Result<Vec<Still>, StillError>) {
        self.outcomes.lock().unwrap().push(outcome);
        self.arrived.notify_all();
    }
}

impl Heard {
    /// The outcomes once there are `count`, from the threads they are given on. A call heard
    /// more than once fails here.
    fn after(&self, count: usize) -> Vec<Result<Vec<Still>, StillError>> {
        let patience = std::time::Duration::from_secs(20);
        let held = self.outcomes.lock().unwrap();
        let (held, waited) = self
            .arrived
            .wait_timeout_while(held, patience, |held| held.len() < count)
            .unwrap();
        assert!(!waited.timed_out(), "waited too long for {count} outcomes");
        assert_eq!(held.len(), count, "one outcome a call");
        held.clone()
    }
}

fn call(operation: u64, heard: &Arc<Heard>) -> StillCall {
    StillCall::new(NonZeroU64::new(operation).unwrap(), heard.clone())
}

/// What the session's write takes of the lane: its waiting message.
fn written(lane: &mut StillLane) -> Option<StillMessage> {
    lane.outgoing.take()
}

const AT: Duration = Duration::from_secs(1000);

/// A PNG of one pixel, whole by the rules a still's images are held to.
fn one_pixel() -> Vec<u8> {
    let chunk = |name: &[u8; 4], body: &[u8]| {
        let length = (body.len() as u32).to_be_bytes();
        [&length[..], name, body, &[0; 4]].concat()
    };
    let header = [
        &1u32.to_be_bytes()[..],
        &1u32.to_be_bytes(),
        &[8, 6, 0, 0, 0],
    ]
    .concat();
    let signature = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    [
        &signature[..],
        &chunk(b"IHDR", &header),
        &chunk(b"IEND", &[]),
    ]
    .concat()
}

#[test]
fn a_still_past_its_deadline_hears_so_and_the_host_is_told_to_stop() {
    let heard = Arc::new(Heard::default());
    let mut lane = StillLane::new(true);
    lane.ask(StillTarget::Window {}, call(1, &heard), AT);
    let mut host = StillHost::new();
    let request = written(&mut lane).expect("the request");
    let Ok(Some(Take { id, .. })) = host.receive(request) else {
        panic!("a still to take");
    };
    lane.due(AT + STILL_DEADLINE - Duration::from_millis(1))
        .unwrap();
    assert_eq!(lane.deadline(), Some(AT + STILL_DEADLINE));
    lane.due(AT + STILL_DEADLINE).unwrap();
    assert_eq!(heard.after(1), [Err(StillError::TimedOut)]);
    let cancel = written(&mut lane).expect("the host is told");
    assert!(matches!(&cancel, StillMessage::Cancel { id: cancelled } if *cancelled == id));

    // Until the host's end of it arrives, another still is busy.
    let busy = Arc::new(Heard::default());
    lane.ask(StillTarget::Window {}, call(2, &busy), AT + STILL_DEADLINE);
    assert_eq!(busy.after(1), [Err(StillError::Busy)]);
    host.receive(cancel).unwrap();
    host.taken(&id, Ok(vec![]));
    while let Some(message) = host.next_message() {
        lane.receive(message).unwrap();
    }
    let next = Arc::new(Heard::default());
    lane.ask(StillTarget::Window {}, call(3, &next), AT + STILL_DEADLINE);
    assert!(matches!(
        written(&mut lane),
        Some(StillMessage::Request { .. })
    ));
    assert_eq!(heard.after(1).len(), 1, "the first heard nothing more");
}

/// A host that never ends a still the lane gave up on, cancelled or past its deadline, has
/// 30 s from the cancel; then the session ends as a protocol error, rather than every later
/// still being busy for the rest of the session. A `begin` arriving meanwhile does not put
/// the end off.
#[test]
fn a_host_that_never_ends_a_still_given_up_on_ends_the_session_thirty_seconds_after_the_cancel() {
    for is_cancelled in [true, false] {
        let heard = Arc::new(Heard::default());
        let mut lane = StillLane::new(true);
        lane.ask(StillTarget::Window {}, call(1, &heard), AT);
        let mut host = StillHost::new();
        let Ok(Some(Take { id, .. })) = host.receive(written(&mut lane).unwrap()) else {
            panic!("a still to take");
        };
        let gave_up = if is_cancelled {
            AT
        } else {
            AT + STILL_DEADLINE
        };
        if is_cancelled {
            lane.cancel(NonZeroU64::new(1).unwrap(), gave_up);
        } else {
            lane.due(gave_up).unwrap();
        }
        assert!(matches!(
            written(&mut lane),
            Some(StillMessage::Cancel { .. })
        ));
        let end = gave_up + GIVEN_UP_DEADLINE;
        assert_eq!(lane.deadline(), Some(end), "cancelled: {is_cancelled}");
        // The host goes on, never reading the cancel.
        let image = rdx_session::still::TakenImage {
            display: None,
            png: one_pixel(),
        };
        host.taken(&id, Ok(vec![image]));
        let begin = host.next_message().unwrap();
        lane.receive(begin).unwrap();
        assert_eq!(lane.due(end - Duration::from_millis(1)), Ok(()));
        assert_eq!(lane.due(end), Err(Error::InvalidProtocol));
        assert_eq!(heard.after(1).len(), 1, "the call heard once");
    }
}

#[test]
fn a_cancel_tells_only_its_own_still_and_one_not_yet_written_reaches_no_host() {
    let heard = Arc::new(Heard::default());
    let mut lane = StillLane::new(true);
    lane.ask(StillTarget::Displays {}, call(1, &heard), AT);
    lane.cancel(NonZeroU64::new(2).unwrap(), AT);
    assert!(lane.is_writing(), "another number cancels nothing");
    lane.cancel(NonZeroU64::new(1).unwrap(), AT);
    assert_eq!(heard.after(1), [Err(StillError::Cancelled)]);
    assert!(written(&mut lane).is_none(), "nothing for the host");
    let next = Arc::new(Heard::default());
    lane.ask(StillTarget::Displays {}, call(3, &next), AT);
    assert!(
        matches!(written(&mut lane), Some(StillMessage::Request { .. })),
        "not busy: the host knew nothing of the first"
    );
}

/// What the end-to-end tests cannot reach: a display of 0, which the facade passes on, and a
/// lane let go of with a call open (a panic of the session's thread).
#[test]
fn a_call_the_lane_cannot_serve_or_lets_go_of_hears_once() {
    let answered = Arc::new(Heard::default());
    let mut lane = StillLane::new(true);
    lane.ask(StillTarget::Display { display: 0 }, call(1, &answered), AT);
    assert_eq!(answered.after(1), [Err(StillError::InvalidTarget)]);
    assert!(!lane.is_writing());

    let dropped = Arc::new(Heard::default());
    let mut lane = StillLane::new(true);
    lane.ask(StillTarget::Window {}, call(1, &dropped), AT);
    drop(lane);
    assert_eq!(dropped.after(1), [Err(StillError::SessionEnded)]);
}
