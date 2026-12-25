//! From the core's threads and the presenter's to a guest window's thread.
//!
//! A call puts what it was told into [`Waiting`] and posts one message; it never waits for
//! the window's thread and never calls back into the core. The lock is held only to put or to
//! take, never across a post, a drop of a picture or a call.
//!
//! A post can fail while the window lives, when its queue is full. What waits then is not
//! left for a later call that may never come (the session's end is the last): the mailbox
//! marks it missed and asks for the window to be painted, which needs no room in the queue,
//! and the window takes what waits as it paints ([`Mailbox::take_missed`]).

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rdx_viewer_core::facade::{
    AudioState, GuestEvents, GuestPicture, GuestSoundEvents, GuestState, MicEvents, MicUiState,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::window::guest::{Delivery, GuestMicState, SoundState, Taken, Waiting};

/// Posted to a guest window when something waits for it. Of the app's own, `WM_APP + 0x10`
/// to `0x12` are the presenter's (`bridge::WM_SHELL_EVENTS`) and the keyboard hook's
/// (`input::win::WM_HOOK_KEY`, and its thread's request), `0x20` to `0x24` the app's, `0x40`
/// and `0x41` an application window's, and `0x50` the kit's.
pub const WM_GUEST_EVENTS: u32 = WM_APP + 0x18;

/// What a guest window was told and has not taken yet.
#[derive(Default)]
pub struct Mailbox {
    waiting: Mutex<Waiting<GuestState, GuestPicture, SoundState, GuestMicState>>,
    /// The window to wake, or 0 before there is one and once it is gone.
    window: AtomicIsize,
    /// A post failed while the window was there: it takes what waits as it paints.
    is_missed: AtomicBool,
}

impl Mailbox {
    pub fn open(&self, hwnd: HWND) {
        self.window.store(hwnd.0 as isize, Ordering::SeqCst);
    }

    /// The window is gone: what waits is dropped, and what is told from now on too.
    pub fn shut(&self) {
        self.window.store(0, Ordering::SeqCst);
        let waited = self.lock().shut();
        drop(waited);
    }

    /// Everything told so far. Window thread.
    pub fn take(&self) -> Taken<GuestState, GuestPicture, SoundState, GuestMicState> {
        self.lock().take()
    }

    /// Whether a post failed since this was last asked, so that the window takes what waits
    /// without the message. Window thread, as it paints.
    pub fn take_missed(&self) -> bool {
        self.is_missed.swap(false, Ordering::SeqCst)
    }

    /// Something the window reads for itself changed (the presenter's video). Any thread.
    pub fn changed(&self) {
        let is_due = self.lock().changed();
        self.wake(is_due);
    }

    fn deliver<T>(&self, delivery: Delivery<T>) {
        // What was put out of the way goes here, with the lock let go.
        drop(delivery.left);
        self.wake(delivery.is_due);
    }

    fn wake(&self, is_due: bool) {
        if !is_due {
            return;
        }
        let window = self.window.load(Ordering::SeqCst);
        if window == 0 {
            self.lock().not_posted();
            return;
        }
        let hwnd = HWND(window as *mut _);
        // SAFETY: posting returns at once, and a window that is gone refuses.
        let is_posted =
            unsafe { PostMessageW(Some(hwnd), WM_GUEST_EVENTS, WPARAM(0), LPARAM(0)) }.is_ok();
        if is_posted {
            return;
        }
        self.lock().not_posted();
        self.is_missed.store(true, Ordering::SeqCst);
        // SAFETY: asks for a paint of the window, which returns at once from any thread and
        // takes no room in its queue; a window that is gone refuses.
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    }

    fn lock(&self) -> MutexGuard<'_, Waiting<GuestState, GuestPicture, SoundState, GuestMicState>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The guest session's events, handed to its window's thread.
pub struct Reports(pub Arc<Mailbox>);

impl GuestEvents for Reports {
    fn on_guest_quality(&self, _status: rdx_viewer_core::facade::QualityStatus) {}

    fn on_guest_state(&self, state: GuestState) {
        let delivery = self.0.lock().state(state);
        self.0.deliver(delivery);
    }

    fn on_guest_picture(&self, picture: GuestPicture) {
        let delivery = self.0.lock().picture(picture);
        self.0.deliver(delivery);
    }
}

/// The guest session's sound, handed to its window's thread: the core's `AudioState` in
/// the window's own words, a failure's reason left out, which the window does not act on.
pub struct SoundReports(pub Arc<Mailbox>);

impl GuestSoundEvents for SoundReports {
    fn on_guest_sound(&self, state: AudioState) {
        let state = match state {
            AudioState::Unavailable => SoundState::Unavailable,
            AudioState::Idle => SoundState::Idle,
            AudioState::Playing => SoundState::Playing,
            AudioState::HostOff => SoundState::HostOff,
            AudioState::HostPaused => SoundState::HostPaused,
            AudioState::NoOutput => SoundState::NoOutput,
            AudioState::Failed { .. } => SoundState::Failed,
        };
        let delivery = self.0.lock().sound(state);
        self.0.deliver(delivery);
    }
}

/// The guest session's microphone state, handed to its window's thread.
pub struct MicReports(pub Arc<Mailbox>);

pub fn guest_mic_state(state: MicUiState) -> GuestMicState {
    match state {
        MicUiState::Unavailable => GuestMicState::Unavailable,
        MicUiState::Off | MicUiState::TurnedOffReconnect | MicUiState::TurnedOffInterrupted => {
            GuestMicState::Off
        }
        MicUiState::HostOff => GuestMicState::HostOff,
        MicUiState::DriverMissing => GuestMicState::DriverMissing,
        MicUiState::Starting => GuestMicState::Starting,
        MicUiState::Active => GuestMicState::Active,
        MicUiState::Paused => GuestMicState::Paused,
        MicUiState::Disallowed => GuestMicState::Disallowed,
        MicUiState::DriverError => GuestMicState::DriverError,
        MicUiState::PermissionDenied => GuestMicState::PermissionDenied,
        MicUiState::NoInputDevice => GuestMicState::NoInputDevice,
    }
}

impl MicEvents for MicReports {
    fn on_mic_state(&self, state: MicUiState) {
        let delivery = self.0.lock().mic(guest_mic_state(state));
        self.0.deliver(delivery);
    }
}
