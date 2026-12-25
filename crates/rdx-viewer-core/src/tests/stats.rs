//! The numbers quality controls add to a session's statistics ("Stats and reasons"),
//! through the facade against the host end in process, with a presenter that shows only
//! some of the frames it decodes.

use super::host::{Host, HostOptions};
use super::{wait_for, Viewer, PRESENTS_EVERY_SECOND_FRAME};
use crate::facade::*;
use std::sync::atomic::Ordering;

/// A presenter that decodes every frame but shows every second one, and hides a quarter of
/// them: the not-presented count is the visible frames left unshown, and the picture delay
/// is of the frames that were shown.
#[test]
fn a_presenter_that_shows_every_second_frame_leaves_the_rest_in_the_not_presented_count() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    viewer
        .presenter
        .behaviour
        .store(PRESENTS_EVERY_SECOND_FRAME, Ordering::Release);
    // A report is an interval, and the first after the switch still holds frames that were
    // all shown: wait for the newest to be clearly of the new way.
    wait_for("a second of every second frame", || {
        let reported = viewer.seen.stats.lock().unwrap();
        reported.last().is_some_and(|stats| {
            let (Some(presented), Some(left)) = (
                stats.frames_presented_per_second,
                stats.frames_decoded_not_presented,
            ) else {
                return false;
            };
            // Half the frames are shown and a quarter are left unshown, so the count is
            // half the presented rate. Hidden frames counted would make it the whole rate.
            presented > 20.0 && (left as f64 - presented / 2.0).abs() <= presented / 8.0 + 2.0
        })
    });

    let reported = viewer.seen.stats.lock().unwrap().clone();
    let stats = reported
        .iter()
        .rev()
        .find(|stats| stats.picture_delay_us.is_some())
        .expect("a report with a picture delay");
    // The harness host stamps capture 3 ms before it submits the frame, on the clock the
    // viewer shares (one process), so a presented frame is at least that old.
    let delay = stats.picture_delay_us.unwrap();
    assert!((3_000..1_000_000).contains(&delay), "{delay}");
    assert!(stats.picture_delay_clock_error_us.is_some());
}
