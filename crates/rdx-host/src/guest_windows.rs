//! Guest links served by the running RDX Host on Windows (feature `guest-links`, on every
//! channel), as a Mac's host serves them (`guest_mac.rs`): `rdx host guest` and the TUI's
//! `/host guest` ask for a link over the host's control pipe, and the host's one guest-link host
//! mints it and shares this computer's primary display with its guest (`served`).
//!
//! The host's loop names its guest links the same way whether or not it was built with them. A
//! host built without them never hands its control pipe a place for guest-link requests, so the
//! pipe refuses each one as not served, and an owner's session has no guest to wait for.

use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "guest-links")]
mod served;
#[cfg(all(feature = "guest-links", feature = "direct-audio"))]
mod sound;
#[cfg(feature = "guest-links")]
mod video;
#[cfg(feature = "guest-links")]
pub(crate) use served::GuestLinks;

#[cfg(not(feature = "guest-links"))]
pub(crate) use unserved::GuestLinks;

/// Whether a capture of the host's own, the desktop preflight's or a guest's, holds the screen.
static SCREEN_CLAIMED: AtomicBool = AtomicBool::new(false);

/// The screen, held by one of the host's own captures outside an owner's session at a time:
/// DXGI makes no second duplication of a display in a process that already holds one, so a
/// preflight beside a guest's capture would fail, and the host read as not ready to the owner
/// whose session should end the guest's. An owner's session needs no claim: the preflight is
/// closed and the guest's capture let go before it is admitted. Let go when dropped.
pub(crate) struct ScreenClaim(());

impl ScreenClaim {
    /// The screen, unless another capture holds it.
    pub(crate) fn try_take() -> Option<Self> {
        SCREEN_CLAIMED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(()))
    }
}

impl Drop for ScreenClaim {
    fn drop(&mut self) {
        SCREEN_CLAIMED.store(false, Ordering::Release);
    }
}

#[cfg(not(feature = "guest-links"))]
mod unserved {
    use rdx_control::WindowsHostControl;
    use rdx_win_desktop::PublicDesktopIdentity;

    /// The guest links of a host built without them: none.
    pub(crate) struct GuestLinks;

    impl GuestLinks {
        pub(crate) fn start(_control: &WindowsHostControl) -> Self {
            Self
        }

        pub(crate) fn status(&self) -> Option<rdx_control::guest::GuestLinks> {
            None
        }

        pub(crate) fn take_change(&self) -> bool {
            false
        }

        pub(crate) fn holds_screen(&self) -> bool {
            false
        }

        pub(crate) fn web_session(&self) -> bool {
            false
        }

        pub(crate) fn mic_active(&self) -> bool {
            false
        }

        pub(crate) fn screen_identity(&self) -> Option<PublicDesktopIdentity> {
            None
        }

        pub(crate) async fn owner_admitting(&self) {}

        pub(crate) fn owner_left(&self) {}

        pub(crate) async fn stop(&mut self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One capture holds the screen at a time, and the next takes it once that one let go.
    #[test]
    fn the_screen_is_held_by_one_capture_at_a_time() {
        let first = ScreenClaim::try_take().expect("a free screen");
        assert!(ScreenClaim::try_take().is_none());
        drop(first);
        assert!(ScreenClaim::try_take().is_some());
    }
}
