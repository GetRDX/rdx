//! A guest's sound on this Windows host (development builds with `direct-audio`): the computer's
//! sound from process loopback, as a Direct session's capture takes it (`direct_sound`,
//! `docs/direct.md` §20.9), encoded by the guest's sound lane ([`GuestSound`]) once the guest
//! listens.
//!
//! Capture opens when the session asks for its sound, right before its begin, so that a guest is
//! offered sound, and its asker and the host's status told it may hear it, only once capture runs:
//! a computer whose capture does not open gives no feed, its guest sees the screen only, and its
//! asker is told this computer shares no sound with guests. Capture takes the
//! sound from then on, and the lane drops every block until the guest listens, so nothing is
//! encoded before. Silence comes as blocks of zeros (`audio_loopback`), so the lane pauses on it
//! as a Direct session's does.
//!
//! A capture fault ends the sound and never the session: the sink fails the feed, the lane ends as
//! one whose capture failed and lets go of the session's sender. The sound is stopped with the
//! session's end, with a begin that was refused, and with an owner's admission, which takes it out
//! and stops it with no lock held before the owner's session starts its own capture (`served`).
//!
//! An elevated host captures the same way: the stream excludes this process's own tree, whatever
//! its rights, and nothing in the capture or the lane reads them. Only a link that takes the
//! guest's pointer is refused there (`served::input_refusal`), since sound is read and not
//! injected. Neither an elevated nor a plain host's guest sound has run on hardware.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use rdx_guest_link::SoundFeed;
use rdx_win_desktop::audio_loopback::LoopbackCapture;

use crate::direct_sound::{Faults, FeedSink};
use crate::guest_sound::GuestSound;

/// Starts the guest's sound lane and opens capture into it: the sound to keep, and the session's
/// end of it. None when either does not start, which the host says once.
pub(super) fn start() -> Option<(GuestSound, SoundFeed)> {
    let Ok((mut sound, feed)) = GuestSound::start() else {
        eprintln!("guest_sound start=failed");
        return None;
    };
    let (sink, faults) = FeedSink::new(sound.audio());
    match catch_unwind(AssertUnwindSafe(|| LoopbackCapture::start(sink))) {
        Ok(Ok(capture)) => {
            sound.keep_capture(Loopback {
                capture: Some(capture),
                faults,
            });
            Some((sound, feed))
        }
        Ok(Err(error)) => {
            eprintln!("guest_sound capture=not_started fault=\"{error}\"");
            None
        }
        Err(_) => {
            eprintln!("guest_sound capture=not_started fault=panicked");
            None
        }
    }
}

/// The guest's process loopback capture, stopped with its sound, which then says once what
/// stopped it before, when something did.
struct Loopback {
    capture: Option<LoopbackCapture>,
    faults: Arc<Faults>,
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // Joins the capture's thread: no block is handed on after this.
        drop(self.capture.take());
        if let Some(error) = self.faults.stopped() {
            eprintln!("guest_sound capture=failed fault=\"{error}\"");
        }
        let ahead = self.faults.ahead();
        if ahead > 0 {
            eprintln!("guest_sound capture_ahead={ahead}");
        }
    }
}
