//! The host's stills against a stand-in platform: what it was handed and told to let go of, and the results it
//! gives when a test says so. The clock is the session's, passed in.

use super::*;
use std::{cell::RefCell, collections::VecDeque};

#[derive(Default)]
struct Stand {
    begun: RefCell<Vec<(u64, Target)>>,
    cancelled: RefCell<Vec<u64>>,
    results: RefCell<VecDeque<(u64, Taken)>>,
}

impl StillPlatform for Stand {
    fn begin(&self, serial: u64, target: Target) {
        self.begun.borrow_mut().push((serial, target));
    }
    fn take_result(&self) -> Option<(u64, Taken)> {
        self.results.borrow_mut().pop_front()
    }
    fn cancel(&self, serial: u64) {
        self.cancelled.borrow_mut().push(serial);
    }
}

impl Stand {
    /// The serial of the newest hand-off.
    fn serial(&self) -> u64 {
        self.begun
            .borrow()
            .last()
            .expect("a still was handed over")
            .0
    }
    fn give(&self, serial: u64, taken: Taken) {
        self.results.borrow_mut().push_back((serial, taken));
    }
}

fn key(byte: u8) -> DisplayKey {
    DisplayKey::new(&[byte; 16])
}

/// A PNG as the wire reads one: the signature, an IHDR of `width` by `height`, `padding` bytes of another chunk
/// and IEND. The wire does not check CRCs, which are zero.
fn png(width: u32, height: u32, padding: usize) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |name: &[u8; 4], body: &[u8]| {
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(body);
        bytes.extend_from_slice(&[0; 4]);
    };
    let mut header = width.to_be_bytes().to_vec();
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &vec![7; padding]);
    chunk(b"IEND", &[]);
    bytes
}

fn named(byte: char) -> StillId {
    StillId::try_from(byte.to_string().repeat(32)).unwrap()
}

fn request(byte: char, target: StillTarget) -> StillMessage {
    StillMessage::Request {
        id: named(byte),
        target,
    }
}

const AT: Duration = Duration::from_secs(1);

/// What a request resolves to in these tests: displays 3 and 1 for every display, the window, and nothing else.
fn resolve(target: StillTarget) -> Result<Resolved, StillReason> {
    match target {
        StillTarget::Window {} => Ok(Resolved::Window),
        StillTarget::Displays {} => Ok(Resolved::Displays(vec![(3, key(3)), (1, key(1))])),
        StillTarget::Display { .. } => Err(StillReason::UnknownDisplay),
    }
}

/// Every message due, in order, as the lane takes each at once, by kind and still.
fn drain(stills: &mut Stills) -> Vec<StillMessage> {
    let mut sent = Vec::new();
    while let Some(message) = stills.due() {
        sent.push(message.clone());
        stills.sent();
    }
    sent
}

/// The failure a message is, of which still; None for any other message.
fn failure(message: &StillMessage) -> Option<(StillId, StillReason)> {
    match message {
        StillMessage::Failed { id, reason } => Some((id.clone(), *reason)),
        _ => None,
    }
}

fn failures(stills: &mut Stills) -> Vec<Option<(StillId, StillReason)>> {
    drain(stills).iter().map(failure).collect()
}

#[test]
fn every_display_is_handed_over_by_key_and_its_images_go_out_under_the_sessions_ids_in_order() {
    let (stand, mut stills) = (Stand::default(), Stills::new());
    stills
        .receive(request('a', StillTarget::Displays {}), AT, &stand, resolve)
        .unwrap();
    assert_eq!(
        *stand.begun.borrow(),
        vec![(1, Target::Displays(vec![key(3), key(1)]))]
    );
    assert!(
        drain(&mut stills).is_empty(),
        "nothing goes before the result"
    );
    // A second request while the first is taken is handed to nobody.
    stills
        .receive(request('b', StillTarget::Window {}), AT, &stand, resolve)
        .unwrap();
    assert_eq!(
        failures(&mut stills),
        vec![Some((named('b'), StillReason::Busy))]
    );
    assert_eq!(stand.begun.borrow().len(), 1);
    let (wide, small) = (png(3456, 2234, 40_000), png(1920, 1080, 10));
    stand.give(stand.serial(), Ok(vec![wide.clone(), small.clone()]));
    stills.turn(AT, &stand);
    let sent = drain(&mut stills);
    let StillMessage::Begin { id: begun, images } = &sent[0] else {
        panic!("a begin first");
    };
    assert_eq!(*begun, named('a'));
    let declared: Vec<_> = images
        .iter()
        .map(|image| (image.display, image.width, image.height, image.bytes))
        .collect();
    assert_eq!(
        declared,
        vec![
            (Some(3), 3456, 2234, wide.len()),
            (Some(1), 1920, 1080, small.len())
        ]
    );
    assert!(matches!(sent.last(), Some(StillMessage::Complete { id }) if *id == named('a')));
}

#[test]
fn a_message_the_lane_did_not_take_stays_due_until_it_does() {
    let (stand, mut stills) = (Stand::default(), Stills::new());
    stills
        .receive(request('a', StillTarget::Window {}), AT, &stand, resolve)
        .unwrap();
    stand.give(stand.serial(), Ok(vec![png(4, 4, 40_000)]));
    stills.turn(AT, &stand);
    assert!(matches!(stills.due(), Some(StillMessage::Begin { .. })));
    // The lane was full: the begin is due again, not the first chunk.
    assert!(matches!(stills.due(), Some(StillMessage::Begin { .. })));
    stills.sent();
    assert!(matches!(
        stills.due(),
        Some(StillMessage::Chunk { offset: 0, .. })
    ));
}

#[test]
fn a_request_that_does_not_resolve_is_answered_why_and_handed_to_nobody() {
    let (stand, mut stills) = (Stand::default(), Stills::new());
    stills
        .receive(
            request('a', StillTarget::Display { display: 9 }),
            AT,
            &stand,
            resolve,
        )
        .unwrap();
    let no_window = |_| Err(StillReason::NoWindow);
    stills
        .receive(request('b', StillTarget::Window {}), AT, &stand, no_window)
        .unwrap();
    assert_eq!(
        failures(&mut stills),
        vec![
            Some((named('a'), StillReason::UnknownDisplay)),
            Some((named('b'), StillReason::NoWindow))
        ]
    );
    assert!(stand.begun.borrow().is_empty());
}

#[test]
fn a_platform_failure_goes_out_as_its_reason_and_a_short_set_of_images_as_capture_failed() {
    let cases = [
        (Err(StillReason::Unavailable), StillReason::Unavailable),
        (Err(StillReason::NotShown), StillReason::NotShown),
        (Ok(vec![png(4, 4, 1)]), StillReason::CaptureFailed),
    ];
    for (taken, reason) in cases {
        let (stand, mut stills) = (Stand::default(), Stills::new());
        stills
            .receive(request('a', StillTarget::Displays {}), AT, &stand, resolve)
            .unwrap();
        stand.give(stand.serial(), taken);
        stills.turn(AT, &stand);
        assert_eq!(failures(&mut stills), vec![Some((named('a'), reason))]);
    }
}

#[test]
fn a_still_not_given_within_the_hand_off_wait_times_out_and_its_late_result_is_dropped() {
    let (stand, mut stills) = (Stand::default(), Stills::new());
    stills
        .receive(request('a', StillTarget::Window {}), AT, &stand, resolve)
        .unwrap();
    assert_eq!(stills.due_at(), Some(AT + HAND_OFF_WAIT));
    stills.turn(AT + HAND_OFF_WAIT - Duration::from_millis(1), &stand);
    assert!(drain(&mut stills).is_empty());
    assert!(stand.cancelled.borrow().is_empty());
    stills.turn(AT + HAND_OFF_WAIT, &stand);
    assert_eq!(
        failures(&mut stills),
        vec![Some((named('a'), StillReason::TimedOut))]
    );
    assert_eq!(*stand.cancelled.borrow(), vec![stand.serial()]);
    assert_eq!(stills.due_at(), None);
    stand.give(stand.serial(), Ok(vec![png(4, 4, 1)]));
    stills.turn(AT + HAND_OFF_WAIT, &stand);
    assert!(drain(&mut stills).is_empty(), "the late result is dropped");
}

#[test]
fn a_cancel_lets_the_platform_go_and_its_late_result_is_not_taken_for_the_next_still() {
    let (stand, mut stills) = (Stand::default(), Stills::new());
    stills
        .receive(request('a', StillTarget::Window {}), AT, &stand, resolve)
        .unwrap();
    let earlier = stand.serial();
    // A cancel of another still is no cancel of this one.
    let other = StillMessage::Cancel { id: named('f') };
    stills.receive(other, AT, &stand, resolve).unwrap();
    assert!(stand.cancelled.borrow().is_empty());
    let cancel = StillMessage::Cancel { id: named('a') };
    stills.receive(cancel, AT, &stand, resolve).unwrap();
    assert_eq!(*stand.cancelled.borrow(), vec![earlier]);
    assert_eq!(
        failures(&mut stills),
        vec![Some((named('a'), StillReason::Cancelled))]
    );
    stills
        .receive(request('b', StillTarget::Window {}), AT, &stand, resolve)
        .unwrap();
    stand.give(earlier, Ok(vec![png(4, 4, 1)]));
    stills.turn(AT, &stand);
    assert!(
        drain(&mut stills).is_empty(),
        "still b waits for its own result"
    );
    stand.give(stand.serial(), Ok(vec![png(4, 4, 1)]));
    stills.turn(AT, &stand);
    assert!(matches!(stills.due(), Some(StillMessage::Begin { id, .. }) if *id == named('b')));
}

#[test]
fn a_stopped_session_lets_the_platform_go_and_owes_nothing() {
    let (stand, mut stills) = (Stand::default(), Stills::new());
    stills
        .receive(request('a', StillTarget::Window {}), AT, &stand, resolve)
        .unwrap();
    stills
        .receive(request('b', StillTarget::Window {}), AT, &stand, resolve)
        .unwrap();
    stills.stop(&stand);
    assert_eq!(*stand.cancelled.borrow(), vec![stand.serial()]);
    assert!(stills.due().is_none(), "the busy answer is not owed either");
    stand.give(stand.serial(), Ok(vec![png(4, 4, 1)]));
    stills.turn(AT, &stand);
    assert!(drain(&mut stills).is_empty());
}
