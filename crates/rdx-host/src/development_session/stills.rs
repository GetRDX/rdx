//! The macOS host's stills (the native-screenshot design, "The host"): the platform the session's loop hands a
//! still's target to, over a mailbox, and the main thread's turn, which copies the window's filter state for a
//! still of the window and starts the still's own thread. That thread takes the still with ScreenCaptureKit
//! (`native/still_capture.m`), never on the main thread or the session's, one still at a time, and leaves the
//! result for a session that still waits for it, which is woken for it. Pictures stay in memory and in the
//! session's messages: nothing here logs one, and logs carry fixed words only.

use super::Shared;
use rdx_host::{
    display_switch::DisplayKey,
    stills::{StillPlatform, Taken, Target},
};
use rdx_session::still::{StillReason, MAX_IMAGE_BYTES, MAX_TOTAL_BYTES};
use std::{
    ffi::c_void,
    sync::{Arc, Weak},
};

/// What the session's loop, the main thread and a still's thread hand each other.
#[derive(Default)]
pub(super) struct StillMailbox {
    /// The session settled `stills`.
    is_negotiated: bool,
    /// The still the loop asked for, until the main thread starts its thread.
    asked: Option<(u64, Target)>,
    /// The still the loop waits for, the newest it handed over: None once it was cancelled.
    wanted: Option<u64>,
    /// A still's thread runs; the next waits for it to end.
    is_running: bool,
    /// The result a still's thread left that the loop has not taken.
    result: Option<(u64, Taken)>,
}

/// `rdx_still_window` (`still_capture.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NativeWindow {
    process_id: i32,
    display_id: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
}

/// `rdx_still_display` (`still_capture.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NativeDisplay {
    display_id: u32,
    width: u32,
    height: u32,
}

extern "C" {
    fn rdx_still_available() -> i32;
    fn rdx_still_allowed() -> i32;
    fn rdx_still_find_display(key: *const u8, display: *mut NativeDisplay) -> i32;
    fn rdx_desktop_capture_still_window(capture: *mut c_void, window: *mut NativeWindow) -> u32;
    fn rdx_still_capture_display(
        display: *const NativeDisplay,
        max_bytes: usize,
        png: *mut *mut u8,
        length: *mut usize,
        width: *mut u32,
        height: *mut u32,
    ) -> i32;
    fn rdx_still_capture_window(
        window: *const NativeWindow,
        max_bytes: usize,
        png: *mut *mut u8,
        length: *mut usize,
        width: *mut u32,
        height: *mut u32,
    ) -> i32;
    fn rdx_still_free(png: *mut u8);
}

/// `RDX_DESKTOP_OK` in `desktop_capture.h`.
const DESKTOP_OK: u32 = 0;
/// The length of a display's key, its UUID.
const KEY_LEN: usize = 16;

/// Whether this Mac can take stills (macOS 14 or later), which decides whether the host offers `stills`. The
/// Screen Recording grant is checked by each still.
pub(crate) fn can_take_stills() -> bool {
    // SAFETY: an availability check, from any thread.
    unsafe { rdx_still_available() == 1 }
}

impl Shared {
    fn still_mailbox(&self) -> std::sync::MutexGuard<'_, StillMailbox> {
        self.stills
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Admission settled `stills` for this session, or did not.
    pub(super) fn settle_stills(&self, is_negotiated: bool) {
        self.still_mailbox().is_negotiated = is_negotiated;
    }

    pub(crate) fn takes_stills(&self) -> bool {
        self.still_mailbox().is_negotiated
    }
}

impl StillPlatform for Shared {
    fn begin(&self, serial: u64, target: Target) {
        let mut mailbox = self.still_mailbox();
        mailbox.asked = Some((serial, target));
        mailbox.wanted = Some(serial);
        let stale = mailbox.result.take();
        drop(mailbox);
        drop(stale);
        self.wake_input();
    }

    fn take_result(&self) -> Option<(u64, Taken)> {
        self.still_mailbox().result.take()
    }

    fn cancel(&self, serial: u64) {
        let mut mailbox = self.still_mailbox();
        if mailbox.wanted != Some(serial) {
            return;
        }
        mailbox.wanted = None;
        let asked = mailbox.asked.take_if(|(asked, _)| *asked == serial);
        drop(mailbox);
        drop(asked);
    }
}

/// What a still's thread takes, as the main thread found it: the window, with its filter state, or each display's
/// id and pixels.
enum Job {
    Window(NativeWindow),
    Displays(Vec<NativeDisplay>),
}

/// The main thread's turn, with the session's capture handle (null before capture exists): a still the loop asked
/// for starts on a thread of its own once no other runs. What the still needs of the main thread is read now
/// ([`job_of`]), and a still it refuses is answered without a thread.
pub(super) fn start_still(shared: &Arc<Shared>, capture: *mut c_void) {
    let (serial, target) = {
        let mut mailbox = shared.still_mailbox();
        if !mailbox.is_negotiated || mailbox.is_running {
            return;
        }
        let Some(asked) = mailbox.asked.take() else {
            return;
        };
        mailbox.is_running = true;
        asked
    };
    let job = match job_of(target, capture) {
        Ok(job) => job,
        Err(reason) => {
            leave(shared, serial, Err(reason));
            return;
        }
    };
    let weak = Arc::downgrade(shared);
    let started = std::thread::Builder::new()
        .name("rdx-still".to_owned())
        .spawn(move || {
            let mut ending = Ending::new(weak, serial);
            ending.taken = take(&ending.shared, serial, &job);
        });
    if started.is_err() {
        crate::direct_media::log_note("stills: the still's thread did not start");
        leave(shared, serial, Err(StillReason::CaptureFailed));
    }
}

/// Leaves still `serial`'s result as its thread ends, however it ends: a thread that unwinds before it has a
/// result leaves `capture_failed`, so the loop is answered and the next still is not kept waiting for a thread
/// that is gone. Its upgrade, and [`is_wanted`]'s, may hold the last strong reference once the session ended, so the
/// session's state may be dropped on this thread: what it owns is plain data, wakes, the input source's release
/// (`CFRelease`, any thread) and the Direct encoder, which capture's callbacks already drop off the main thread.
struct Ending {
    shared: Weak<Shared>,
    serial: u64,
    taken: Taken,
}

impl Ending {
    fn new(shared: Weak<Shared>, serial: u64) -> Self {
        Self {
            shared,
            serial,
            taken: Err(StillReason::CaptureFailed),
        }
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        let taken = std::mem::replace(&mut self.taken, Err(StillReason::CaptureFailed));
        if let Some(shared) = self.shared.upgrade() {
            leave(&shared, self.serial, taken);
        }
    }
}

/// What a still of `target` hands its thread, read on the main thread so that the thread asks CoreGraphics nothing
/// of displays or of the grant: `unavailable` without the Screen Recording grant, and `not_shown` for a session
/// whose capture shows no window, or a display that is not active now. Main thread.
fn job_of(target: Target, capture: *mut c_void) -> Result<Job, StillReason> {
    // SAFETY: a check of the grant that never asks for it, on the main thread, which this turn runs on.
    if unsafe { rdx_still_allowed() } != 1 {
        return Err(StillReason::Unavailable);
    }
    match target {
        Target::Window => window_state(capture).map(Job::Window),
        Target::Displays(keys) => keys
            .iter()
            .map(find_display)
            .collect::<Option<Vec<_>>>()
            .map(Job::Displays),
    }
    .ok_or(StillReason::NotShown)
}

/// The active display whose key is `key`, with its pixels now. Main thread.
fn find_display(key: &DisplayKey) -> Option<NativeDisplay> {
    let key = key.as_bytes();
    // A key of another length names no display of this Mac.
    if key.len() != KEY_LEN {
        return None;
    }
    let mut display = NativeDisplay::default();
    // SAFETY: a 16-byte key and a writable display, on the main thread; the call keeps neither.
    (unsafe { rdx_still_find_display(key.as_ptr(), &mut display) } == 1).then_some(display)
}

/// The window's filter state while the capture shows the window. Main thread.
fn window_state(capture: *mut c_void) -> Option<NativeWindow> {
    if capture.is_null() {
        return None;
    }
    let mut window = NativeWindow::default();
    // SAFETY: the main thread passes a live capture handle for this turn, and a writable state.
    let state = unsafe { rdx_desktop_capture_still_window(capture, &mut window) };
    (state == DESKTOP_OK).then_some(window)
}

/// A still's thread ended with `taken`: the result is left for a loop that still waits for it, which is woken,
/// and a still that waits meanwhile is started by the main thread's next turn, which is woken too. A result
/// nobody waits for is dropped, outside the lock.
fn leave(shared: &Shared, serial: u64, taken: Taken) {
    let mut mailbox = shared.still_mailbox();
    mailbox.is_running = false;
    let is_wanted = mailbox.wanted == Some(serial);
    let (stale, dropped) = if is_wanted {
        (mailbox.result.replace((serial, taken)), None)
    } else {
        (None, Some(taken))
    };
    let has_next = mailbox.asked.is_some();
    drop(mailbox);
    drop((stale, dropped));
    if is_wanted {
        shared.wake_sender();
    }
    if has_next {
        shared.wake_input();
    }
}

/// Whether the loop of a session that is still there waits for still `serial`.
fn is_wanted(shared: &Weak<Shared>, serial: u64) -> bool {
    shared
        .upgrade()
        .is_some_and(|shared| shared.still_mailbox().wanted == Some(serial))
}

/// Takes `job`'s images, one display at a time, each within what is left of [`MAX_TOTAL_BYTES`]. A still that is
/// no longer waited for stops before its next display, so the thread outlives a cancel by one capture's own bounded
/// wait at most. On a still's thread only.
fn take(shared: &Weak<Shared>, serial: u64, job: &Job) -> Taken {
    match job {
        Job::Window(window) => capture_window(window, MAX_IMAGE_BYTES).map(|png| vec![png]),
        Job::Displays(displays) => {
            let mut images = Vec::with_capacity(displays.len());
            let mut left = MAX_TOTAL_BYTES;
            for display in displays {
                if !is_wanted(shared, serial) {
                    return Err(StillReason::Cancelled);
                }
                let png = capture_display(display, left.min(MAX_IMAGE_BYTES))?;
                left -= png.len();
                images.push(png);
            }
            Ok(images)
        }
    }
}

fn capture_display(display: &NativeDisplay, max_bytes: usize) -> Result<Vec<u8>, StillReason> {
    if max_bytes == 0 {
        return Err(StillReason::TooLarge);
    }
    captured(|png, length, width, height| {
        // SAFETY: a display the main thread found and writable outputs; the call keeps none of them.
        unsafe { rdx_still_capture_display(display, max_bytes, png, length, width, height) }
    })
}

fn capture_window(window: &NativeWindow, max_bytes: usize) -> Result<Vec<u8>, StillReason> {
    captured(|png, length, width, height| {
        // SAFETY: a valid window state and writable outputs; the call keeps none of them.
        unsafe { rdx_still_capture_window(window, max_bytes, png, length, width, height) }
    })
}

/// The PNG a native capture gave, copied out of the memory it allocated, which is then freed; or why it gave
/// none, by `RDX_STILL_*` of `still_capture.h`.
fn captured(
    capture: impl FnOnce(*mut *mut u8, *mut usize, *mut u32, *mut u32) -> i32,
) -> Result<Vec<u8>, StillReason> {
    let (mut png, mut length, mut width, mut height) = (std::ptr::null_mut(), 0usize, 0u32, 0u32);
    let outcome = capture(&mut png, &mut length, &mut width, &mut height);
    if outcome != 0 {
        return Err(match outcome {
            1 => StillReason::Unavailable,
            2 => StillReason::NotShown,
            4 => StillReason::TimedOut,
            5 => StillReason::TooLarge,
            _ => StillReason::CaptureFailed,
        });
    }
    if png.is_null() {
        return Err(StillReason::CaptureFailed);
    }
    // SAFETY: CAPTURED wrote `length` bytes the native side allocated at `png`, freed below and never again.
    let bytes = unsafe { std::slice::from_raw_parts(png, length) }.to_vec();
    // SAFETY: `png` came from the capture and is freed once.
    unsafe { rdx_still_free(png) };
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    //! The mailbox between the session's loop and a still's thread, as a thread ends with a
    //! result. The capture itself needs the Screen Recording grant and runs only on hardware.

    use super::*;

    fn displays() -> Target {
        Target::Displays(vec![DisplayKey::new(&[1; 16])])
    }

    /// A still's thread that ends after the loop let go of its still, or after the loop handed
    /// over a newer one, leaves nothing the loop takes; the still the loop waits for is taken
    /// once, and a thread that ends with a still waiting lets the main thread start it.
    #[test]
    fn only_the_still_the_loop_waits_for_is_left_for_it_and_only_once() {
        let shared = Shared::default();
        shared.settle_stills(true);
        shared.begin(1, displays());
        shared.cancel(1);
        leave(&shared, 1, Ok(vec![vec![1]]));
        assert!(shared.take_result().is_none(), "cancelled");

        shared.begin(2, displays());
        shared.begin(3, displays());
        leave(&shared, 2, Ok(vec![vec![2]]));
        assert!(shared.take_result().is_none(), "superseded");
        assert!(shared.still_mailbox().asked.is_some(), "still 3 waits");
        leave(&shared, 3, Err(StillReason::NotShown));
        let taken = shared.take_result();
        assert!(matches!(taken, Some((3, Err(StillReason::NotShown)))));
        assert!(shared.take_result().is_none(), "taken once");
        // A cancel of a still whose result was left already changes nothing.
        shared.cancel(3);
        assert!(!shared.still_mailbox().is_running);
    }

    /// A still's thread that unwinds before it has a result leaves `capture_failed` for the
    /// loop that waits for it, and a still asked for meanwhile can start: a panic does not
    /// leave the session's stills waiting for a thread that is gone.
    #[test]
    fn a_still_thread_that_unwinds_leaves_capture_failed_and_lets_the_next_start() {
        let shared = Arc::new(Shared::default());
        shared.settle_stills(true);
        shared.begin(1, displays());
        {
            // As the main thread does as it starts still 1's thread.
            let mut mailbox = shared.still_mailbox();
            mailbox.asked = None;
            mailbox.is_running = true;
        }
        let weak = Arc::downgrade(&shared);
        let ended = std::thread::spawn(move || {
            let _ending = Ending::new(weak, 1);
            panic!("a capture that unwinds");
        })
        .join();
        assert!(ended.is_err(), "the thread unwound");
        let taken = shared.take_result();
        assert!(
            matches!(taken, Some((1, Err(StillReason::CaptureFailed)))),
            "{:?}",
            taken.map(|(serial, taken)| (serial, taken.err()))
        );
        assert!(
            !shared.still_mailbox().is_running,
            "the next still may start"
        );
    }
}
