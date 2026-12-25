//! Guest links served by the running RDX Host on a Mac (feature `guest-links`, on every
//! channel). `rdx host guest` and the TUI's `/host guest` ask for a link over the host's
//! control socket, and the host's one [`GuestHost`] mints it and serves its guest, so Screen
//! Recording and Accessibility stay this host's.
//!
//! The guest-link service calls its [`SharedDesktop`] on a desktop thread of its own.
//! ScreenCaptureKit and posted input are main-thread only, so [`MacDesktop`] hands every begin,
//! pointer, key and end to the main thread through a bounded [`Mailbox`] and a run-loop source that
//! wakes it, and reads pictures from a [`Slot`] the capture callback fills with the capture's own
//! buffers: JPEG pictures, read on the CPU only when asked for, and the frames its [`MacVideo`]
//! scales on the GPU and encodes in H.264 or HEVC. Stops and releases happen on the main thread too.
//!
//! A guest whose link was minted with `--audio` is offered this Mac's sound, in a host built with
//! `direct-audio` ([`GuestSound`]): its capture takes ScreenCaptureKit's sound, never the Core
//! Audio tap a Direct session prefers (whose first start can raise the System Audio Recording
//! prompt), from the begin, since the capture sets up its sound as it begins; the sound is encoded
//! only once the guest listens.
//!
//! One capture owner: a guest's capture and input run only on the main thread, which also
//! starts the owner's sessions. A guest is begun only while no owner session holds the
//! occupancy mark; when an owner's session is admitted, the main thread ends the guest's
//! capture on its next turn and starts the owner's session only once that capture is let go
//! (or, past [`STOP_LATE`], with a line in the log).

use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::NonNull,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};

use rdx_control::{guest::GuestOpenRefusal, HostControl};
#[cfg(feature = "direct-audio")]
use rdx_guest_link::SoundFeed;
use rdx_guest_link::{
    control::{GuestHost, OnState, Start},
    cursor_feed, ButtonPointer, Codec, CursorFeed, CursorKeyword, CursorSample, CursorSender,
    DesktopFault, FrameWake, Latched, Motion, Picture, Pointer, ServiceConfig, SessionSummary,
    SharedDesktop, VideoCodec, VideoFault, VideoRate, VideoSource, Wheel,
};
use rdx_host::media_primitives::StereoPcm10ms;
use rdx_input::{KeyTransition, PhysicalKey};

use rdx_host::direct_encoder::{Codec as EncoderCodec, EncoderStats};
use rdx_host::guest_video::{self, GuestVideo, PixelBuffer};

#[cfg(feature = "direct-audio")]
use crate::audio_feed::AudioFeed;
use crate::desktop_input::{DesktopInput, Geometry, MOTION_LIMIT};
use crate::lifecycle_log::log_lifecycle;
use crate::mic_setting::Allowing as MicAllowing;

mod asker;
mod input;

use input::{Counted, CountedInput, GuestInput, Held, Passage};

#[cfg(feature = "direct-audio")]
use crate::guest_sound::GuestSound;

/// A host built without the Opus codec (`direct-audio`) shares no sound with its guests.
#[cfg(not(feature = "direct-audio"))]
enum GuestSound {}

#[cfg(not(feature = "direct-audio"))]
impl GuestSound {
    fn audio(&self) -> Arc<AudioFeed> {
        match *self {}
    }
}

/// A host built without the codec has no sound feed: no guest's capture takes sound.
#[cfg(not(feature = "direct-audio"))]
enum AudioFeed {}

#[cfg(not(feature = "direct-audio"))]
impl AudioFeed {
    fn publish(&self, _block: StereoPcm10ms) -> Result<bool, &'static str> {
        match *self {}
    }

    fn close(&self) {
        match *self {}
    }
}

/// The asks waiting for the main thread. A desktop thread with more waits for room.
const ASKS: usize = 64;
/// Upper bound for discrete non-mergeable events on the direct non-blocking input path.
const ASKS_DIRECT: usize = 256;
const DESKTOP_PIXELS_NV12: u32 = 1;
/// How long a desktop thread waits for room, or for the main thread to answer a begin, before
/// it takes the screen as failed. The main thread answers within a turn of its run loop.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// How long a guest's capture may take to stop before the host goes on without it: an owner's
/// session then starts beside it, and no guest is begun until it has stopped.
const STOP_LATE: Duration = Duration::from_secs(6);
/// How long a guest's pointers may find the display's geometry unreadable before the session
/// ends as the screen's fault (`unbound`).
const GEOMETRY_GRACE: Duration = Duration::from_secs(1);
/// The most frames a second a guest's capture samples: the most its video is coded at.
/// ScreenCaptureKit samples no faster than the display refreshes, so a display slower than this is
/// sampled at its refresh.
const GUEST_FPS: u32 = guest_video::MAX_FPS;
/// The capture a guest is sent pictures of: no larger than the pictures it is sent.
const CAPTURE: CaptureConfig = CaptureConfig {
    max_width: rdx_guest_link::MAX_VIDEO_SIDE as u32,
    max_height: rdx_guest_link::MAX_VIDEO_SIDE as u32,
    fps: 60,
};

const DESKTOP_OK: u32 = 0;
const PHASE_IDLE: u32 = 0;
const PHASE_FINISHED: u32 = 6;
const OUTCOME_ACTIVE: u32 = 0;

/// How often the main thread samples `NSCursor` while local OS cursor mode is active (~25 Hz).
const CURSOR_SAMPLE_INTERVAL: Duration = rdx_input::cursor::SAMPLE_INTERVAL;
/// Unsent kernel TCP send buffer threshold applied to macOS outbound relay sockets.
const TCP_NOTSENT_LOWAT_BYTES: libc::c_int = 32 * 1024;
/// macOS `<netinet/tcp.h>` `TCP_NOTSENT_LOWAT` socket option (not re-exported by `libc`).
const MACOS_TCP_NOTSENT_LOWAT: libc::c_int = 0x201;

/// Sets `TCP_NOTSENT_LOWAT` on macOS outbound relay sockets so kernel send buffers exert prompt
/// backpressure instead of piling frames up in kernel space.
fn tune_macos_tcp_notsent_lowat(fd: std::os::fd::RawFd) {
    // SAFETY: `fd` is a live TCP socket owned by the caller for the duration of this hook.
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            MACOS_TCP_NOTSENT_LOWAT,
            (&TCP_NOTSENT_LOWAT_BYTES as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// What the guest's desktop thread asks the main thread to do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ask {
    /// Begin capture for an admitted guest; the main thread answers by this ticket. The capture
    /// takes sound too, into the feed given, for a guest whose link carries it.
    Begin(u64, Option<Heard>),
    /// Attach the session's coalescing cursor feed sender for local OS cursor streaming.
    CursorAttach(CursorFeedHandle),
    /// Show (`true`) or suppress (`false`) the macOS cursor inside ScreenCaptureKit frames.
    CursorVisible(bool),
    /// An absolute pointer, in pixels of a picture of this size.
    Pointer(Aim, (u16, u16)),
    /// A movement of display points, posted as a drag of the buttons `from` held before it,
    /// and the buttons held after it. One that changes no button takes the next movement that
    /// changes none of them either ([`Mailbox::post`]). The mailbox sets `from` as it is
    /// queued; the main thread does not read it.
    Motion {
        dx: i32,
        dy: i32,
        from: Held,
        held: Held,
    },
    /// Wheel steps in pixels, where the pointer is.
    Wheel {
        horizontal: i16,
        vertical: i16,
    },
    /// A key of a guest that was offered keys.
    Key(PhysicalKey, KeyTransition),
    /// Resize capture output to `(width, height)` (`(0, 0)` restores display native size),
    /// coalesced with any pending `CaptureSize`.
    CaptureSize(u16, u16),
    End,
}

/// Wrapper around [`CursorSender`] so `Ask` keeps `Debug`/`PartialEq`/`Eq` for mailbox tests.
#[derive(Clone)]
struct CursorFeedHandle(CursorSender);

impl PartialEq for CursorFeedHandle {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for CursorFeedHandle {}

impl std::fmt::Debug for CursorFeedHandle {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("CursorFeedHandle")
    }
}

impl Ask {
    /// Whether this is the guest's input, which a session's end takes back.
    fn is_input(&self) -> bool {
        matches!(
            self,
            Self::Pointer(..) | Self::Motion { .. } | Self::Wheel { .. } | Self::Key(..)
        )
    }
}

/// Where a guest points, in pixels of its picture, and the buttons it holds after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Aim {
    x: u16,
    y: u16,
    held: Held,
}

/// The feed a guest's capture publishes its sound into, handed to the main thread with the begin.
#[derive(Clone)]
struct Heard(Arc<AudioFeed>);

impl PartialEq for Heard {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Heard {}

impl std::fmt::Debug for Heard {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Heard")
    }
}

struct Mail {
    asks: VecDeque<Ask>,
    /// The newest begin the main thread answered, by its ticket.
    answered: Option<(u64, Result<(), DesktopFault>)>,
    ticket: u64,
    /// The host stops: nothing more is asked or answered.
    closed: bool,
    /// The session's input asks so far.
    queued: Queued,
    /// The buttons held after the last input ask handed in, kept across [`Mailbox::take`];
    /// none again as a session ends or begins.
    held: Held,
    /// Last ScreenCaptureKit capture size requested (`None` means native `(0, 0)`), reset on
    /// session begin and end so duplicate polls never wake the main thread.
    capture_size: Option<(u16, u16)>,
}

/// A session's input asks: the pointers queued for the main thread, the input its end took back
/// and the keys among it, the movements handed in and those of them added into one waiting, and
/// the wheels handed in.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Queued {
    posted: u32,
    withdrawn: u32,
    keys_withdrawn: u32,
    motions: u32,
    merged: u32,
    wheels: u32,
}

impl Mail {
    /// Gives a movement the buttons held before it: those the last input ask left held.
    fn stamp(&self, ask: &mut Ask) {
        if let Ask::Motion { from, .. } = ask {
            *from = self.held;
        }
    }

    /// Adds a movement (stamped) into the last ask waiting when both are movements that change
    /// no button, with the same buttons held, and both sums stay within [`MOTION_LIMIT`]:
    /// exactly, so nothing is dropped or added. A movement that presses or lets go moves as a
    /// drag of the buttons before it, so one added into it would move with the wrong buttons.
    fn add_into_last(&mut self, ask: &Ask) -> bool {
        let Ask::Motion { dx, dy, from, held } = *ask else {
            return false;
        };
        let Some(Ask::Motion {
            dx: last_x,
            dy: last_y,
            from: last_from,
            held: last_held,
        }) = self.asks.back_mut()
        else {
            return false;
        };
        let (x, y) = (last_x.saturating_add(dx), last_y.saturating_add(dy));
        let is_same_buttons = *last_from == *last_held && *last_held == from && from == held;
        if !is_same_buttons || x.abs() > MOTION_LIMIT || y.abs() > MOTION_LIMIT {
            return false;
        }
        (*last_x, *last_y) = (x, y);
        self.queued.motions = self.queued.motions.saturating_add(1);
        self.queued.merged = self.queued.merged.saturating_add(1);
        true
    }

    /// Follows the buttons an input ask handed in leaves held.
    fn follow(&mut self, ask: &Ask) {
        match ask {
            Ask::Pointer(aim, _) => self.held = aim.held,
            Ask::Motion { held, .. } => self.held = *held,
            Ask::Wheel { .. }
            | Ask::Key(..)
            | Ask::CaptureSize(..)
            | Ask::CursorAttach(..)
            | Ask::CursorVisible(..)
            | Ask::Begin(..)
            | Ask::End => {}
        }
    }

    /// Counts an input ask queued.
    fn count(&mut self, ask: &Ask) {
        let count = match ask {
            Ask::Pointer(..) => &mut self.queued.posted,
            Ask::Motion { .. } => &mut self.queued.motions,
            Ask::Wheel { .. } => &mut self.queued.wheels,
            Ask::Key(..)
            | Ask::CaptureSize(..)
            | Ask::CursorAttach(..)
            | Ask::CursorVisible(..)
            | Ask::Begin(..)
            | Ask::End => return,
        };
        *count = count.saturating_add(1);
    }

    /// Coalesces a trailing same-buttons, same-size pointer move when the direct input queue is
    /// already carrying pressure, so hover/drag bursts never block the async runtime.
    fn replace_last_pointer(&mut self, ask: &Ask) -> bool {
        let Ask::Pointer(aim, size) = *ask else {
            return false;
        };
        if aim.held != self.held {
            return false;
        }
        let Some(Ask::Pointer(last, last_size)) = self.asks.back_mut() else {
            return false;
        };
        if last.held != aim.held || *last_size != size {
            return false;
        }
        last.x = aim.x;
        last.y = aim.y;
        self.queued.posted = self.queued.posted.saturating_add(1);
        true
    }

    /// Coalesces a trailing wheel step by exact pixel sum when the direct input queue is already
    /// carrying pressure, so trackpad scroll bursts never trip [`ASKS_DIRECT`].
    fn merge_last_wheel(&mut self, ask: &Ask) -> bool {
        let Ask::Wheel {
            horizontal,
            vertical,
        } = *ask
        else {
            return false;
        };
        let Some(Ask::Wheel {
            horizontal: last_h,
            vertical: last_v,
        }) = self.asks.back_mut()
        else {
            return false;
        };
        let (Some(h), Some(v)) = (last_h.checked_add(horizontal), last_v.checked_add(vertical))
        else {
            return false;
        };
        *last_h = h;
        *last_v = v;
        self.queued.wheels = self.queued.wheels.saturating_add(1);
        true
    }
}

/// Asks from the guest's desktop thread to the main thread, and the main thread's answers.
struct Mailbox {
    mail: Mutex<Mail>,
    changed: Condvar,
    /// Wakes the main thread. Called with no lock held.
    waker: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Mailbox {
    fn new() -> Self {
        Self {
            mail: Mutex::new(Mail {
                asks: VecDeque::new(),
                answered: None,
                ticket: 0,
                closed: false,
                queued: Queued::default(),
                held: Held::NONE,
                capture_size: None,
            }),
            changed: Condvar::new(),
            waker: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Mail> {
        self.mail.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn wait<'a>(
        &self,
        mail: MutexGuard<'a, Mail>,
        deadline: Instant,
    ) -> Option<MutexGuard<'a, Mail>> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let (mail, _) = self
            .changed
            .wait_timeout(mail, left)
            .unwrap_or_else(|error| error.into_inner());
        Some(mail)
    }

    fn wake(&self) {
        if let Some(wake) = self.waker.get() {
            wake();
        }
    }

    /// Desktop thread: hands `ask` on, waiting while the main thread has no room for it. None
    /// is dropped; a host that stops, or a main thread that takes nothing, fails the screen. A
    /// movement that can be added into the last ask waiting ([`Mail::add_into_last`]) takes no
    /// room and never waits, so movement piled up behind a busy main thread is posted as one.
    fn post(&self, mut ask: Ask) -> Result<(), DesktopFault> {
        let deadline = Instant::now() + ANSWER_WAIT;
        let mut mail = self.lock();
        mail.stamp(&mut ask);
        if !mail.closed && mail.add_into_last(&ask) {
            mail.follow(&ask);
            drop(mail);
            self.wake();
            return Ok(());
        }
        while !mail.closed && mail.asks.len() >= ASKS {
            mail = self.wait(mail, deadline).ok_or(DesktopFault::Failed)?;
        }
        if mail.closed {
            return Err(DesktopFault::Failed);
        }
        mail.count(&ask);
        mail.follow(&ask);
        mail.asks.push_back(ask);
        drop(mail);
        self.wake();
        Ok(())
    }

    /// Desktop thread: asks the main thread to begin capture, with its sound into `sound` when
    /// given, and waits for its answer. One that does not come is taken back with an end, which
    /// comes after it.
    fn begin(&self, sound: Option<Heard>) -> Result<(), DesktopFault> {
        let ticket = {
            let mut mail = self.lock();
            // A session begins holding no button and at native capture size.
            mail.held = Held::NONE;
            mail.capture_size = None;
            mail.ticket += 1;
            mail.ticket
        };
        self.post(Ask::Begin(ticket, sound))?;
        let deadline = Instant::now() + ANSWER_WAIT;
        let mut mail = self.lock();
        loop {
            if let Some((answered, result)) = mail.answered {
                if answered == ticket {
                    mail.answered = None;
                    return result;
                }
            }
            if mail.closed {
                return Err(DesktopFault::Failed);
            }
            mail = match self.wait(mail, deadline) {
                Some(mail) => mail,
                None => {
                    // A capture the main thread begins after this is ended by the end.
                    let _ = self.post(Ask::End);
                    return Err(DesktopFault::Failed);
                }
            };
        }
    }

    /// Session async task: hands input straight to the main thread without ever blocking on a
    /// Condvar, bypassing `rdx-guest-desktop` video work. Pure motion merges into any trailing
    /// matching motion; pure hover/drag pointer moves coalesce once the queue reaches [`ASKS`].
    fn try_post_direct(&self, mut ask: Ask) -> Result<(), DesktopFault> {
        let mut mail = self.lock();
        if mail.closed {
            return Err(DesktopFault::Failed);
        }
        mail.stamp(&mut ask);
        if mail.add_into_last(&ask) {
            mail.follow(&ask);
            drop(mail);
            self.wake();
            return Ok(());
        }
        if mail.asks.len() >= ASKS
            && (mail.replace_last_pointer(&ask) || mail.merge_last_wheel(&ask))
        {
            drop(mail);
            self.wake();
            return Ok(());
        }
        if mail.asks.len() >= ASKS_DIRECT {
            return Err(DesktopFault::Failed);
        }
        mail.count(&ask);
        mail.follow(&ask);
        mail.asks.push_back(ask);
        drop(mail);
        self.wake();
        Ok(())
    }

    /// Updates ScreenCaptureKit's target capture size without waiting; no-ops when unchanged and
    /// coalesces with any queued `CaptureSize` ask. `(0, 0)` restores native capture size.
    fn post_capture_size(&self, width: u16, height: u16) {
        let target = (width > 0 && height > 0).then_some((width, height));
        let mut mail = self.lock();
        if mail.closed || mail.capture_size == target {
            return;
        }
        mail.capture_size = target;
        let (w, h) = target.unwrap_or((0, 0));
        for ask in mail.asks.iter_mut().rev() {
            if let Ask::CaptureSize(prev_w, prev_h) = ask {
                *prev_w = w;
                *prev_h = h;
                drop(mail);
                self.wake();
                return;
            }
        }
        mail.asks.push_back(Ask::CaptureSize(w, h));
        drop(mail);
        self.wake();
    }

    /// Non-blocking cursor visibility toggle, coalesced with any queued `CursorVisible` ask.
    fn post_cursor_visible(&self, visible: bool) {
        let mut mail = self.lock();
        if mail.closed {
            return;
        }
        for ask in mail.asks.iter_mut().rev() {
            if let Ask::CursorVisible(prev) = ask {
                *prev = visible;
                drop(mail);
                self.wake();
                return;
            }
        }
        mail.asks.push_back(Ask::CursorVisible(visible));
        drop(mail);
        self.wake();
    }

    /// Non-blocking attach of a session's cursor feed sender.
    fn post_cursor_attach(&self, sender: CursorSender) {
        let mut mail = self.lock();
        if mail.closed {
            return;
        }
        mail.asks
            .retain(|ask| !matches!(ask, Ask::CursorAttach(..) | Ask::CursorVisible(..)));
        mail.asks
            .push_back(Ask::CursorAttach(CursorFeedHandle(sender)));
        drop(mail);
        self.wake();
    }

    /// Withdraws all queued unapplied input asks immediately without posting `Ask::End` yet.
    fn withdraw_input(&self) {
        {
            let mut mail = self.lock();
            let (mut withdrawn, mut keys) = (0_u32, 0_u32);
            mail.asks.retain(|ask| {
                if ask.is_input() {
                    withdrawn = withdrawn.saturating_add(1);
                    keys = keys.saturating_add(u32::from(matches!(ask, Ask::Key(..))));
                }
                !ask.is_input()
            });
            mail.queued.withdrawn = mail.queued.withdrawn.saturating_add(withdrawn);
            mail.queued.keys_withdrawn = mail.queued.keys_withdrawn.saturating_add(keys);
            mail.held = Held::NONE;
        }
        self.changed.notify_all();
    }

    /// Desktop thread: the session ended. Its input the main thread has not taken, keys
    /// included, is taken back, so none reaches the screen after the end; the main thread's end
    /// lets go of the buttons and the keys the guest holds. Only the desktop thread posts, so
    /// none can come between.
    fn end(&self) -> Result<(), DesktopFault> {
        self.withdraw_input();
        {
            let mut mail = self.lock();
            mail.capture_size = None;
            mail.asks.retain(|ask| {
                !matches!(
                    ask,
                    Ask::CaptureSize(..) | Ask::CursorAttach(..) | Ask::CursorVisible(..)
                )
            });
        }
        self.post(Ask::End)
    }

    /// Main thread, at a session's end: the input asks since the last end. The next
    /// session's input comes only after its begin, which comes after this.
    fn passage(&self) -> Queued {
        std::mem::take(&mut self.lock().queued)
    }

    /// Main thread: every ask waiting, in order.
    fn take(&self) -> Vec<Ask> {
        let asks = self.lock().asks.drain(..).collect();
        self.changed.notify_all();
        asks
    }

    /// Main thread: answers the begin of `ticket`.
    fn answer(&self, ticket: u64, result: Result<(), DesktopFault>) {
        self.lock().answered = Some((ticket, result));
        self.changed.notify_all();
    }

    /// Main thread: the host stops. Every wait ends, and every ask from now on fails.
    fn close(&self) {
        let mut mail = self.lock();
        mail.closed = true;
        mail.asks.clear();
        drop(mail);
        self.changed.notify_all();
    }
}

/// A frame of the capture: its own buffer, retained, which nothing reads on the CPU until a JPEG
/// picture is asked for.
type Frame = PixelBuffer;

#[derive(Default)]
struct Pictures {
    /// The newest frame, and when the capture queue handed it over.
    frame: Option<(Arc<Frame>, Instant)>,
    /// Native physical pixel size of the captured display (capped to `MAX_VIDEO_SIDE`), kept
    /// independent of dynamic `rdx_desktop_capture_set_max_size` scaling.
    native: Option<(u16, u16)>,
    /// How many frames the capture has put, of every guest: the newest frame's number.
    count: u64,
    fault: Option<DesktopFault>,
    /// The session's word that the newest frame changed.
    wake: Option<FrameWake>,
}

/// The newest frame of the guest's capture, and why the screen no longer serves the guest. The
/// JPEG path ([`Slot::picture`]) and the video source ([`Slot::newest`]) each see every newest
/// frame: neither takes it from the other.
#[derive(Default)]
struct Slot(Mutex<Pictures>);

impl Slot {
    fn lock(&self) -> MutexGuard<'_, Pictures> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Forgets the last guest's frame, fault and wake. The count goes on, so a frame of this guest
    /// is newer than any the last one was given. What it forgets is let go with no lock held, as
    /// in every method here that replaces a frame or a wake.
    fn reset(&self) {
        let forgotten = {
            let mut pictures = self.lock();
            let count = pictures.count;
            std::mem::replace(
                &mut *pictures,
                Pictures {
                    count,
                    ..Pictures::default()
                },
            )
        };
        drop(forgotten);
    }

    /// Capture queue: the newest frame. The session's wake is called with no lock held, once the
    /// frame is there to be latched.
    fn put(&self, frame: Frame) {
        let arrived = Instant::now();
        let (replaced, wake) = {
            let mut pictures = self.lock();
            let replaced = pictures.frame.replace((Arc::new(frame), arrived));
            pictures.count += 1;
            (replaced, pictures.wake.clone())
        };
        drop(replaced);
        if let Some(wake) = wake {
            wake.frame();
        }
    }

    /// Desktop thread: the session's wake, from now until the session ends.
    fn watch(&self, wake: Option<FrameWake>) {
        let replaced = std::mem::replace(&mut self.lock().wake, wake);
        drop(replaced);
    }

    /// The first fault stands, waking the desktop loop immediately so still TCP video does not wait.
    fn fail(&self, fault: DesktopFault) {
        let wake = {
            let mut pictures = self.lock();
            pictures.fault.get_or_insert(fault);
            pictures.wake.clone()
        };
        if let Some(wake) = wake {
            wake.frame();
        }
    }

    fn fault(&self) -> Option<DesktopFault> {
        self.lock().fault
    }

    fn set_native(&self, width: u32, height: u32) {
        if let Some(size) = fit_native(width, height) {
            self.lock().native = Some(size);
        }
    }

    fn native(&self) -> Option<(u16, u16)> {
        self.lock().native
    }

    /// The newest frame, its number and when the capture handed it over, or none before the
    /// guest's first.
    fn newest(&self) -> Result<Option<(u64, Arc<Frame>, Instant)>, DesktopFault> {
        let pictures = self.lock();
        if let Some(fault) = pictures.fault {
            return Err(fault);
        }
        Ok(pictures
            .frame
            .as_ref()
            .map(|(frame, arrived)| (pictures.count, Arc::clone(frame), *arrived)))
    }

    /// Desktop thread: the newest frame as a picture, when it is newer than the one numbered
    /// `given`, which it then numbers. The pixels are converted with no lock held.
    fn picture(&self, given: &mut u64) -> Result<Option<Picture>, DesktopFault> {
        let Some((count, frame, _)) = self.newest()?.filter(|(count, ..)| count > given) else {
            return Ok(None);
        };
        *given = count;
        // A buffer whose pixels cannot be read leaves the guest nothing to be shown.
        let rgba = frame.rgba().ok_or(DesktopFault::Failed)?;
        Ok(Some(Picture {
            width: frame.width(),
            height: frame.height(),
            rgba,
        }))
    }
}

/// The screen as the guest-link service sees it, on its desktop thread.
pub(crate) struct MacDesktop {
    mailbox: Arc<Mailbox>,
    slot: Arc<Slot>,
    /// The number of the last frame given as a JPEG picture.
    given: u64,
    /// The sound of the session that begins or runs, for a guest whose link carries it.
    sound: Option<GuestSound>,
    /// Host reverse-microphone setting tracked across Web Connect & Guest Link sessions.
    #[allow(dead_code)]
    mic: Arc<MicAllowing>,
    /// Live remote-microphone indicator shared with the host viewing notice and menu bar.
    mic_active: Arc<AtomicBool>,
}

impl MacDesktop {
    /// Desktop thread: an absolute pointer for the main thread, in pixels of a picture of
    /// `size`, with the buttons held after it.
    fn queue_pointer(&self, aim: Aim, size: (u16, u16)) -> Result<(), DesktopFault> {
        self.queue(Ask::Pointer(aim, size))
    }

    /// Desktop thread: a movement of display points for the main thread, with the buttons held
    /// after it.
    fn queue_motion(&self, dx: i16, dy: i16, held: Held) -> Result<(), DesktopFault> {
        let (dx, dy) = (dx.into(), dy.into());
        // The mailbox gives it the buttons held before it.
        let from = Held::NONE;
        self.queue(Ask::Motion { dx, dy, from, held })
    }

    /// Desktop thread: wheel steps in pixels for the main thread, where the pointer is.
    fn queue_wheel(&self, horizontal: i16, vertical: i16) -> Result<(), DesktopFault> {
        self.queue(Ask::Wheel {
            horizontal,
            vertical,
        })
    }

    /// Hands the guest's input on, unless the screen no longer serves the guest.
    fn queue(&self, ask: Ask) -> Result<(), DesktopFault> {
        if let Some(fault) = self.slot.fault() {
            return Err(fault);
        }
        self.mailbox.post(ask)
    }
}

impl SharedDesktop for MacDesktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        let heard = self.sound.as_ref().map(|sound| Heard(sound.audio()));
        let begun = self.mailbox.begin(heard);
        if begun.is_err() {
            // No end follows a refused begin: its sound is let go here.
            self.sound = None;
        }
        begun
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        // Restore native capture size if a prior video path narrowed ScreenCaptureKit.
        self.mailbox.post_capture_size(0, 0);
        self.slot.picture(&mut self.given)
    }

    /// Never reached: a desktop that applies the pointer is handed every pointer through
    /// [`pointer`](Self::pointer), so the session no longer calls this.
    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let held = Held::from_down(pointer.down);
        let (x, y) = (pointer.x, pointer.y);
        self.queue_pointer(Aim { x, y, held }, size)
    }

    fn applies_pointer(&self) -> bool {
        true
    }

    fn pointer(&mut self, pointer: ButtonPointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let held = Held::from_bits(pointer.buttons.bits());
        let (x, y) = (pointer.x, pointer.y);
        self.queue_pointer(Aim { x, y, held }, size)
    }

    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        let held = Held::from_bits(motion.buttons().bits());
        self.queue_motion(motion.dx(), motion.dy(), held)
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        self.queue_wheel(wheel.dx(), wheel.dy())
    }

    fn applies_keys(&self) -> bool {
        true
    }

    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
        self.queue(Ask::Key(key, transition))
    }

    fn end(&mut self) {
        self.slot.watch(None);
        // Nothing of the guest's sound reaches the session after its end.
        self.sound = None;
        self.mic_active.store(false, Ordering::Release);
        // A host that stops ended the capture itself.
        let _ = self.mailbox.end();
    }

    /// Viewer-to-host microphone feed for Web Connect and opt-in `--input --mic` Guest Links,
    /// backed by the same `VirtualMicBackend` and `host-mic.json` setting as Direct sessions.
    #[cfg(feature = "direct-audio")]
    fn mic(&mut self) -> Option<rdx_guest_link::MicFeed> {
        let session = self.mic.open();
        if !session.now().allows {
            session.went_by(session.now().turn);
            return None;
        }
        let active = Arc::clone(&self.mic_active);
        let notice: Arc<dyn Fn(bool) + Send + Sync> =
            Arc::new(move |live| active.store(live, Ordering::Release));
        Some(crate::direct_mic::GuestMicSink::feed(
            crate::virtual_mic::platform_backend(),
            session,
            notice,
        ))
    }

    /// The guest's sound, from the capture its begin starts. One that cannot start leaves the
    /// guest without sound, never without the session.
    #[cfg(feature = "direct-audio")]
    fn sound(&mut self) -> Option<SoundFeed> {
        // A feed a session's end did not let go is let go first.
        self.sound = None;
        match GuestSound::start() {
            Ok((sound, feed)) => {
                self.sound = Some(sound);
                Some(feed)
            }
            Err(_) => {
                log_lifecycle("guest_sound start=failed");
                None
            }
        }
    }

    fn watch(&mut self, wake: FrameWake) {
        self.slot.watch(Some(wake));
    }

    fn summary(&mut self, summary: &SessionSummary) {
        log_lifecycle(&summary.to_string());
    }

    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        // The Direct host's own hardware encoder, not OpenH264, whose licence is an open question (#247). A Mac
        // without one serves its guests in JPEG.
        let encoder = GuestVideo::new()?;
        Some(Box::new(MacVideo {
            mailbox: Arc::clone(&self.mailbox),
            slot: Arc::clone(&self.slot),
            encoder,
            latched: None,
            seen: 0,
            latched_at: None,
        }))
    }

    fn thread_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        Some(Arc::new(crate::direct_media::prefer_interactive_scheduling))
    }

    fn tcp_socket_hook(&self) -> Option<Arc<dyn Fn(std::os::fd::RawFd) + Send + Sync>> {
        Some(Arc::new(tune_macos_tcp_notsent_lowat))
    }

    fn cursor(&mut self) -> Option<CursorFeed> {
        let (sender, feed) = cursor_feed();
        self.mailbox.post_cursor_attach(sender);
        Some(feed)
    }

    fn set_cursor_visible(&mut self, visible: bool) {
        self.mailbox.post_cursor_visible(visible);
    }

    fn cursor_tick(&mut self) {
        self.mailbox.wake();
    }

    fn input_channel(&mut self) -> Option<Box<dyn SharedDesktop>> {
        Some(Box::new(MacDirectInput {
            mailbox: Arc::clone(&self.mailbox),
            slot: Arc::clone(&self.slot),
            active: true,
        }))
    }
}

/// Non-blocking direct input handle used by the session's async task to push pointer, motion,
/// wheel, and key input straight to the macOS main-thread [`Mailbox`] without waiting behind video
/// work on `rdx-guest-desktop`.
struct MacDirectInput {
    mailbox: Arc<Mailbox>,
    slot: Arc<Slot>,
    active: bool,
}

impl MacDirectInput {
    fn push(&self, ask: Ask) -> Result<(), DesktopFault> {
        if !self.active {
            return Ok(());
        }
        if let Some(fault) = self.slot.fault() {
            return Err(fault);
        }
        self.mailbox.try_post_direct(ask)
    }
}

impl SharedDesktop for MacDirectInput {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        Ok(None)
    }

    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let held = Held::from_down(pointer.down);
        self.push(Ask::Pointer(
            Aim {
                x: pointer.x,
                y: pointer.y,
                held,
            },
            size,
        ))
    }

    fn applies_pointer(&self) -> bool {
        true
    }

    fn pointer(&mut self, pointer: ButtonPointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let held = Held::from_bits(pointer.buttons.bits());
        self.push(Ask::Pointer(
            Aim {
                x: pointer.x,
                y: pointer.y,
                held,
            },
            size,
        ))
    }

    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        let held = Held::from_bits(motion.buttons().bits());
        self.push(Ask::Motion {
            dx: motion.dx().into(),
            dy: motion.dy().into(),
            from: Held::NONE,
            held,
        })
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        self.push(Ask::Wheel {
            horizontal: wheel.dx(),
            vertical: wheel.dy(),
        })
    }

    fn applies_keys(&self) -> bool {
        true
    }

    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
        self.push(Ask::Key(key, transition))
    }

    fn withdraw_input(&mut self) {
        self.mailbox.withdraw_input();
    }

    fn end(&mut self) {
        self.active = false;
    }
}

/// Fits display native pixel dimensions within [`rdx_guest_link::MAX_VIDEO_SIDE`] proportionally
/// (even scaled axis, at least 2 px) so 5K/6K displays preserve aspect ratio.
fn fit_native(width: u32, height: u32) -> Option<(u16, u16)> {
    if width == 0 || height == 0 {
        return None;
    }
    let cap = u64::from(rdx_guest_link::MAX_VIDEO_SIDE);
    let (w, h) = (u64::from(width), u64::from(height));
    let (w, h) = if w <= cap && h <= cap {
        (w, h)
    } else if w >= h {
        let scaled = (h * cap + w / 2) / w;
        (cap, (scaled & !1).max(2))
    } else {
        let scaled = (w * cap + h / 2) / h;
        ((scaled & !1).max(2), cap)
    };
    Some((u16::try_from(w).ok()?, u16::try_from(h).ok()?))
}

/// A guest's video on this Mac: the capture's newest `420v` NV12 (or BGRA) buffer, sized at capture
/// via `rdx_desktop_capture_set_max_size` (scaled on the GPU only during resize transitions) and
/// coded in H.264 or HEVC by the Direct host's VideoToolbox encoder ([`GuestVideo`]).
struct MacVideo {
    mailbox: Arc<Mailbox>,
    slot: Arc<Slot>,
    encoder: GuestVideo,
    latched: Option<Arc<Frame>>,
    /// The number of the frame latched.
    seen: u64,
    /// When the capture handed over the frame latched.
    latched_at: Option<Instant>,
}

impl VideoSource for MacVideo {
    fn codecs(&self) -> u8 {
        GuestVideo::codecs()
            .into_iter()
            .map(|codec| match codec {
                EncoderCodec::H264 => Codec::H264.bit(),
                EncoderCodec::Hevc => Codec::Hevc.bit(),
                EncoderCodec::Hevc444 => 0,
            })
            .fold(0, |bits, bit| bits | bit)
    }

    /// A screen that failed fails the source; the session then asks for a JPEG picture, which says why.
    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let newest = self.slot.newest().map_err(|_| VideoFault::Failed)?;
        let mut is_new = false;
        if let Some((count, frame, arrived)) = newest.filter(|(count, ..)| *count > self.seen) {
            self.seen = count;
            self.latched = Some(frame);
            self.latched_at = Some(arrived);
            is_new = true;
        }
        Ok(self.latched.as_ref().map(|frame| {
            let (width, height) = self
                .slot
                .native()
                .unwrap_or((frame.width(), frame.height()));
            Latched {
                width,
                height,
                is_new,
            }
        }))
    }

    fn captured_at(&self) -> Option<Instant> {
        self.latched_at
    }

    fn submit(&mut self, size: (u16, u16), codec: VideoCodec, key: bool) -> Result<(), VideoFault> {
        let Some(frame) = self.latched.as_ref() else {
            return Err(VideoFault::Failed);
        };
        let codec = match codec {
            VideoCodec::H264 => EncoderCodec::H264,
            VideoCodec::Hevc => EncoderCodec::Hevc,
            // VideoToolbox has no AV1 encoder, so a Mac never offers AV1 (docs/direct.md §8.1).
            VideoCodec::Av1 => return Err(VideoFault::Failed),
        };
        self.mailbox.post_capture_size(size.0, size.1);
        let max_size = self
            .slot
            .native()
            .unwrap_or((frame.width(), frame.height()));
        self.encoder
            .submit_frame_bounded(frame, max_size, size, codec, key)
            .map_err(|_| VideoFault::Failed)
    }

    fn poll(&mut self) -> rdx_guest_link::VideoPoll {
        self.encoder.poll()
    }

    fn watch_output(&mut self, wake: FrameWake) {
        self.encoder.watch_output(wake);
    }

    fn set_rate(&mut self, rate: VideoRate) {
        self.encoder
            .set_rate(rate.bits_per_second, rate.frames_per_second, rate.max_qp);
    }
}

/// A session's video source is dropped when the session ends or its video fails: its encoder says
/// what it did then.
impl Drop for MacVideo {
    fn drop(&mut self) {
        log_lifecycle(&video_line(&self.encoder.stats()));
    }
}

/// What a guest's encoder did, as one lifecycle line of fixed names and numbers.
fn video_line(stats: &EncoderStats) -> String {
    let codec = match stats.codec {
        Some(EncoderCodec::H264) => "h264",
        Some(EncoderCodec::Hevc) => "hevc",
        Some(EncoderCodec::Hevc444) => "hevc444",
        None => "none",
    };
    format!(
        "guest_video frames={} keys={} dropped={} sessions={} encode_us={}/{}/{} companion={} codec={codec}",
        stats.encoded,
        stats.key_frames,
        stats.dropped,
        stats.sessions,
        stats.encode_p50_us,
        stats.encode_p90_us,
        stats.encode_max_us,
        u8::from(stats.companion),
    )
}

/// What a guest's pointer comes to when the captured display's geometry cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unbound {
    /// The display may be changing: this pointer is dropped.
    Drop,
    /// It has been unreadable too long: the capture no longer follows its display.
    Fault,
}

/// The capture reads its display's geometry as it was when it began, and refuses to give it
/// once the display no longer matches, as after a change of resolution, arrangement or
/// rotation, and it does not take the new one. A pointer then has nowhere to go, so pointers
/// are dropped only for [`GEOMETRY_GRACE`] after the first that found none (`lost`), and past
/// it the guest's session ends as the screen's fault rather than drop every pointer.
fn unbound(lost: &mut Option<Instant>, now: Instant) -> Unbound {
    let since = *lost.get_or_insert(now);
    if now.saturating_duration_since(since) >= GEOMETRY_GRACE {
        Unbound::Fault
    } else {
        Unbound::Drop
    }
}

/// What the main thread does with a guest's begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BeginStep {
    Start,
    /// The last guest's capture is still stopping; the begin is answered once it has.
    Wait,
    Refuse(DesktopFault),
}

/// Where the guest's capture stands as a begin is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageWord {
    Idle,
    Stopping,
    /// Stopping for longer than [`STOP_LATE`].
    Late,
}

/// A guest is begun only while none of the owner's sessions holds the occupancy mark, from an
/// installed host, with no capture of the last guest left.
fn begin_step(owner_busy: bool, stage: StageWord, allowed: impl FnOnce() -> bool) -> BeginStep {
    if owner_busy {
        return BeginStep::Refuse(DesktopFault::OwnerSession);
    }
    match stage {
        StageWord::Stopping => BeginStep::Wait,
        StageWord::Late => BeginStep::Refuse(DesktopFault::Failed),
        StageWord::Idle if allowed() => BeginStep::Start,
        StageWord::Idle => BeginStep::Refuse(DesktopFault::Failed),
    }
}

/// What a stopping capture comes to on a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopStep {
    Release,
    Wait,
    /// It has not finished in [`STOP_LATE`]: the host goes on, and keeps its context.
    Late,
}

/// A capture is released only while it is idle (never begun) or finished: ScreenCaptureKit
/// may still call one that is not, so its context is kept for as long as it does not finish.
/// `phase` is `None` when the snapshot failed.
fn stop_step(phase: Option<u32>, is_past_late: bool, was_late: bool) -> StopStep {
    match phase {
        Some(PHASE_IDLE | PHASE_FINISHED) => StopStep::Release,
        _ if is_past_late && !was_late => StopStep::Late,
        _ => StopStep::Wait,
    }
}

/// Whether a state the capture reported ends the guest's screen: any end the host did not ask
/// for. While the host stops it, none is.
fn is_capture_fault(state: CaptureState, stopping: bool) -> bool {
    !stopping && (state.outcome != OUTCOME_ACTIVE || state.phase == PHASE_FINISHED)
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureConfig {
    max_width: u32,
    max_height: u32,
    fps: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureState {
    phase: u32,
    outcome: u32,
    cleanup: u32,
}

/// What the capture's callbacks reach. Freed only once the capture is released.
struct CaptureContext {
    slot: Arc<Slot>,
    stopping: AtomicBool,
    /// Where the guest's sound goes, for a guest whose link carries it.
    sound: Option<Arc<AudioFeed>>,
}

/// One ScreenCaptureKit capture of the main display, on the main thread. Dropped without a
/// release, it keeps its handle and context: that is the capture that never finished.
struct Capture {
    handle: NonNull<c_void>,
    context: NonNull<CaptureContext>,
}

impl Capture {
    /// Creates and begins a capture, which takes the Mac's sound into `sound` too when given.
    /// The sound is ScreenCaptureKit's, under the Screen Recording grant the picture already
    /// uses, never the Core Audio tap a Direct session prefers: a tap's first start can ask
    /// macOS for System Audio Recording on the owner's screen, and a guest must not cause that
    /// prompt. One created that did not begin is handed back to be stopped and released.
    fn start(slot: &Arc<Slot>, sound: Option<Arc<AudioFeed>>) -> Result<Self, Option<Self>> {
        let audio = sound.is_some().then_some(on_audio as AudioCallback);
        let context = Box::into_raw(Box::new(CaptureContext {
            slot: Arc::clone(slot),
            stopping: AtomicBool::new(false),
            sound,
        }));
        let mut handle = std::ptr::null_mut();
        // SAFETY: main thread; `context` lives until the capture is released.
        let created = unsafe {
            rdx_desktop_capture_create(
                &CAPTURE,
                on_frame,
                audio,
                on_state,
                context.cast(),
                &mut handle,
            )
        };
        let handle = match NonNull::new(handle) {
            Some(handle) if created == DESKTOP_OK => handle,
            _ => {
                // SAFETY: no capture was made, so nothing calls the context.
                drop(unsafe { Box::from_raw(context) });
                return Err(None);
            }
        };
        let capture = Self {
            handle,
            context: NonNull::new(context).expect("from a Box"),
        };
        // SAFETY: main thread, a live handle that has not begun; `context` lives as long as it.
        let watched = unsafe {
            rdx_desktop_capture_set_pixel_callback(handle.as_ptr(), on_pixels, context.cast())
        };
        // Capture `420v` NV12 directly when hardware video is available and NV12 is not disabled
        // by the development preference (matching RDX Direct). `PixelBuffer::rgba` still converts
        // `420v` to RGBA if the guest falls back to JPEG.
        let nv12 = !GuestVideo::codecs().is_empty()
            && unsafe { rdx_desktop_capture_nv12_preference() } != 0;
        let formatted = if nv12 {
            // SAFETY: main thread, a live handle that has not begun.
            unsafe { rdx_desktop_capture_set_pixel_format(handle.as_ptr(), DESKTOP_PIXELS_NV12) }
        } else {
            DESKTOP_OK
        };
        // SAFETY: main thread, a live handle that has not begun.
        let sampled = unsafe { rdx_desktop_capture_set_frame_rate(handle.as_ptr(), GUEST_FPS) };
        // SAFETY: main thread, a live handle.
        if watched != DESKTOP_OK
            || formatted != DESKTOP_OK
            || sampled != DESKTOP_OK
            || unsafe { rdx_desktop_capture_begin(handle.as_ptr()) } != DESKTOP_OK
        {
            return Err(Some(capture));
        }
        Ok(capture)
    }

    fn set_max_size(&self, max_width: u16, max_height: u16) {
        // SAFETY: main thread, a live handle.
        unsafe {
            let _ = rdx_desktop_capture_set_max_size(
                self.handle.as_ptr(),
                u32::from(max_width),
                u32::from(max_height),
            );
        }
    }

    fn set_cursor_visible(&self, visible: bool) {
        // SAFETY: main thread, a live handle.
        unsafe {
            let _ =
                rdx_desktop_capture_set_cursor_visible(self.handle.as_ptr(), i32::from(visible));
        }
    }

    fn context(&self) -> &CaptureContext {
        // SAFETY: freed only by `release`, which consumes the capture.
        unsafe { self.context.as_ref() }
    }

    fn phase(&self) -> Option<u32> {
        let mut state = CaptureState {
            phase: 0,
            outcome: 0,
            cleanup: 0,
        };
        // SAFETY: main thread, a live handle.
        let read = unsafe { rdx_desktop_capture_snapshot(self.handle.as_ptr(), &mut state) };
        (read == DESKTOP_OK).then_some(state.phase)
    }

    fn geometry(&self) -> Option<Geometry> {
        let mut geometry = std::mem::MaybeUninit::<Geometry>::zeroed();
        // SAFETY: main thread, a live handle; the geometry is plain numbers.
        let read = unsafe {
            rdx_desktop_capture_get_geometry(self.handle.as_ptr(), geometry.as_mut_ptr())
        };
        (read == DESKTOP_OK).then(|| unsafe { geometry.assume_init() })
    }

    /// From here on, nothing the capture delivers reaches the guest.
    fn mark_stopping(&self) {
        self.context().stopping.store(true, Ordering::Release);
    }

    fn stop(&self) {
        // SAFETY: main thread, a live handle.
        unsafe { rdx_desktop_capture_stop(self.handle.as_ptr()) };
    }

    fn release(self) -> Result<(), Self> {
        // SAFETY: main thread, a live handle; a refused release leaves it live.
        if unsafe { rdx_desktop_capture_release(self.handle.as_ptr()) } != DESKTOP_OK {
            return Err(self);
        }
        // SAFETY: a released capture calls its context no more.
        drop(unsafe { Box::from_raw(self.context.as_ptr()) });
        Ok(())
    }
}

/// The capture's copy of a frame's bytes, which a guest's capture never asks for: [`on_pixels`]
/// answers every sample with 0, and the capture copies bytes only for a sample its pixel callback
/// answers otherwise. The capture takes no capture without a frame callback all the same.
extern "C" fn on_frame(
    _context: *mut c_void,
    _bytes: *const u8,
    _length: usize,
    _width: usize,
    _height: usize,
    _stride: usize,
    _timestamp_us: i64,
) {
}

/// Capture queue, every complete sample: keeps the capture's own buffer as the newest frame, a
/// retain and no copy, and wakes the session. Returns 0, so the capture copies no bytes of it.
extern "C" fn on_pixels(context: *mut c_void, pixels: *mut c_void, _timestamp_us: i64) -> i32 {
    // SAFETY: the context lives until the capture is released, after its last callback.
    let context = unsafe { &*context.cast::<CaptureContext>() };
    if context.stopping.load(Ordering::Acquire) || pixels.is_null() {
        return 0;
    }
    let put = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the capture lends a valid buffer for this callback; the retain keeps it.
        if let Some(frame) = unsafe { PixelBuffer::retain(pixels) } {
            context.slot.put(frame);
        }
    }));
    if put.is_err() {
        context.slot.fail(DesktopFault::Failed);
    }
    0
}

/// The capture's sound callback, as `desktop_capture.h` declares it.
type AudioCallback = extern "C" fn(*mut c_void, *const i16, usize, i64);

/// Capture's sound queue, one 10 ms block of 48 kHz stereo at a time, which the guest's sound lane
/// takes from the feed. A block the feed refuses, or a callback that panics, ends the guest's
/// sound and never its session: the feed fails, and its lane ends as one whose capture failed and
/// lets the session's feed go. Only a host built with `direct-audio` registers it.
extern "C" fn on_audio(context: *mut c_void, samples: *const i16, count: usize, timestamp_us: i64) {
    // SAFETY: as in `on_frame`.
    let context = unsafe { &*context.cast::<CaptureContext>() };
    let Some(sound) = context.sound.as_ref() else {
        return;
    };
    if context.stopping.load(Ordering::Acquire) {
        return;
    }
    let published = catch_unwind(AssertUnwindSafe(|| {
        if samples.is_null() {
            return Err("capture_audio_bounds");
        }
        // SAFETY: the capture lends `count` samples until this returns.
        let borrowed = unsafe { std::slice::from_raw_parts(samples, count) };
        let samples = borrowed.try_into().map_err(|_| "capture_audio_bounds")?;
        let block =
            StereoPcm10ms::new(samples, timestamp_us).map_err(|_| "capture_audio_invalid")?;
        sound.publish(block).map(|_| ())
    }));
    if !matches!(published, Ok(Ok(()))) {
        #[cfg(feature = "direct-audio")]
        sound.fail();
        #[cfg(not(feature = "direct-audio"))]
        sound.close();
    }
}

extern "C" fn on_state(context: *mut c_void, state: CaptureState) {
    // SAFETY: as in `on_frame`.
    let context = unsafe { &*context.cast::<CaptureContext>() };
    if is_capture_fault(state, context.stopping.load(Ordering::Acquire)) {
        context.slot.fail(DesktopFault::Failed);
    }
}

enum Stage {
    Idle,
    Running {
        capture: Capture,
        /// The captured display, once capture runs.
        display: Option<u32>,
    },
    Stopping {
        capture: Capture,
        since: Instant,
        late: bool,
    },
}

/// Main-thread state for streaming the macOS system cursor while a viewer uses local OS cursor.
struct MacCursor {
    sender: CursorSender,
    visible: bool,
    known_hash: Option<u64>,
    next_sample: Instant,
}

impl MacCursor {
    fn new(sender: CursorSender) -> Self {
        Self {
            sender,
            visible: true,
            known_hash: None,
            next_sample: Instant::now(),
        }
    }

    fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible {
            self.known_hash = None;
            self.next_sample = Instant::now();
        }
    }

    fn poll(&mut self, now: Instant) {
        if self.visible || !self.sender.is_local() || now < self.next_sample {
            return;
        }
        self.next_sample = now + CURSOR_SAMPLE_INTERVAL;
        // Fast path: match hidden cursor (-2) or standard AppKit system cursor keywords (0..=13)
        // in 1–2 wire bytes without PNG extraction work.
        // SAFETY: main thread only.
        let keyword = unsafe { rdx_guest_cursor_keyword() };
        if keyword == -2 {
            self.known_hash = None;
            self.sender.send(CursorSample::Hidden);
            return;
        }
        if let Some(kw) = u8::try_from(keyword).ok().and_then(CursorKeyword::of_byte) {
            self.known_hash = None;
            self.sender.send(CursorSample::Keyword(kw));
            return;
        }
        if let Some((hash, image)) = crate::cursor_session::sample_system_cursor(self.known_hash) {
            // Cache the hash even when unrenderable so we don't re-extract/re-encode every 40 ms.
            self.known_hash = Some(hash);
            let sample = match image {
                Some(image) => CursorSample::Image {
                    hash,
                    width: image.width,
                    height: image.height,
                    hotspot_x: image.hotspot_x,
                    hotspot_y: image.hotspot_y,
                    scale: image.scale,
                    png: image.png,
                },
                None => CursorSample::Keyword(CursorKeyword::Default),
            };
            self.sender.send(sample);
        }
    }
}

/// The guest's screen on the main thread: its capture, its input and the begin it answers.
struct GuestScreen {
    mailbox: Arc<Mailbox>,
    slot: Arc<Slot>,
    /// The host's occupancy mark, which an owner's session holds from its admission on.
    owner: Arc<AtomicBool>,
    stage: Stage,
    /// A begin waiting for the last guest's capture to stop, with the feed for its sound.
    pending: Option<(u64, Option<Heard>)>,
    /// Active session's local-cursor sampler and visibility state.
    cursor: Option<MacCursor>,
    input: GuestInput<CountedInput>,
    /// Whether this session's input fault was said.
    said_input: bool,
    /// When this session's pointers began to find the display's geometry unreadable.
    unbound_since: Option<Instant>,
    /// How far this session's pointers got, and whether a capture began for it.
    passage: Passage,
    counts: Counted,
    begun: bool,
}

impl GuestScreen {
    /// Everything the desktop thread asked, then the capture's own state. Main thread.
    fn turn(&mut self) {
        for ask in self.mailbox.take() {
            match ask {
                Ask::Begin(ticket, sound) => {
                    self.pending = Some((ticket, sound));
                    self.answer_pending();
                }
                Ask::CursorAttach(CursorFeedHandle(sender)) => {
                    self.cursor = Some(MacCursor::new(sender));
                }
                Ask::CursorVisible(visible) => {
                    if let Stage::Running { capture, .. } = &self.stage {
                        capture.set_cursor_visible(visible);
                    }
                    if let Some(cursor) = self.cursor.as_mut() {
                        cursor.set_visible(visible);
                    }
                }
                Ask::Pointer(aim, size) => self.pointer(aim, size),
                Ask::Motion { dx, dy, held, .. } => self.motion(dx, dy, held),
                Ask::Wheel {
                    horizontal,
                    vertical,
                } => self.wheel(horizontal, vertical),
                Ask::Key(key, transition) => self.key(key, transition),
                Ask::CaptureSize(width, height) => {
                    if let Stage::Running { capture, .. } = &self.stage {
                        capture.set_max_size(width, height);
                    }
                }
                Ask::End => self.end(),
            }
        }
        self.watch_running();
        if matches!(self.stage, Stage::Running { .. }) {
            if let Some(cursor) = self.cursor.as_mut() {
                cursor.poll(Instant::now());
            }
        }
        self.advance_stop();
        self.answer_pending();
    }

    fn stage_word(&self) -> StageWord {
        match self.stage {
            Stage::Stopping { late: true, .. } => StageWord::Late,
            Stage::Stopping { .. } => StageWord::Stopping,
            // A capture still running when a guest begins is one whose end never came; it is
            // stopped and the begin waits for it.
            Stage::Idle | Stage::Running { .. } => StageWord::Idle,
        }
    }

    fn answer_pending(&mut self) {
        let Some(ticket) = self.pending.as_ref().map(|(ticket, _)| *ticket) else {
            return;
        };
        if matches!(self.stage, Stage::Running { .. }) {
            self.end_capture();
        }
        self.advance_stop();
        let step = begin_step(
            self.owner.load(Ordering::Acquire),
            self.stage_word(),
            // SAFETY: a check of this process's bundle.
            || unsafe { rdx_video_installation_allowed() } == 1,
        );
        let fault = match step {
            BeginStep::Wait => return,
            BeginStep::Refuse(fault) => Some(fault),
            BeginStep::Start => None,
        };
        let sound = self.pending.take().and_then(|(_, sound)| sound);
        let result = match fault {
            Some(fault) => Err(fault),
            None => self.start(sound),
        };
        self.mailbox.answer(ticket, result);
    }

    fn start(&mut self, sound: Option<Heard>) -> Result<(), DesktopFault> {
        self.slot.reset();
        self.said_input = false;
        self.unbound_since = None;
        match Capture::start(&self.slot, sound.map(|Heard(feed)| feed)) {
            Ok(capture) => {
                log_lifecycle("guest_capture started");
                self.begun = true;
                self.stage = Stage::Running {
                    capture,
                    display: None,
                };
                Ok(())
            }
            Err(made) => {
                log_lifecycle("guest_capture start=failed");
                if let Some(capture) = made {
                    self.stop_capture(capture);
                }
                Err(DesktopFault::Failed)
            }
        }
    }

    /// Ends a capture that an owner's session needs, whose display went away, or that
    /// reported a fault of its own.
    fn watch_running(&mut self) {
        let Stage::Running { capture, display } = &mut self.stage else {
            return;
        };
        if let Some(geometry) = capture.geometry() {
            let (w, h) = geometry.pixels();
            self.slot.set_native(w, h);
            if display.is_none() {
                *display = Some(geometry.display_id());
            }
        }
        let ended = if self.owner.load(Ordering::Acquire) {
            Some((DesktopFault::OwnerSession, "owner_session"))
        } else if self.slot.fault().is_some() {
            Some((DesktopFault::Failed, "failed"))
        } else if display.is_some_and(|display| !display_online(display)) {
            Some((DesktopFault::Failed, "display_gone"))
        } else {
            None
        };
        if let Some((fault, word)) = ended {
            self.slot.fail(fault);
            log_lifecycle(&format!("guest_capture ended={word}"));
            self.end_capture();
        }
    }

    /// The captured display's geometry for an input the main thread took: None, and the input
    /// dropped as idle, with no guest capture running; Some(None) while the geometry cannot be
    /// read, which [`Self::follow`] judges once the input was applied.
    fn input_geometry(&mut self) -> Option<Option<Geometry>> {
        self.passage.taken = self.passage.taken.saturating_add(1);
        let Stage::Running { capture, .. } = &self.stage else {
            self.passage.idle = self.passage.idle.saturating_add(1);
            return None;
        };
        Some(capture.geometry())
    }

    /// Says what became of an input that went to the display with its geometry, or without it
    /// (`is_bound` false). One dropped for want of the geometry counts as unbound, but the
    /// letting go of what the guest holds is applied even then ([`input::UNBOUND`]); once the
    /// geometry has been unreadable for [`GEOMETRY_GRACE`], the capture ends as the screen's
    /// fault.
    fn follow(&mut self, is_bound: bool, applied: Result<(), &'static str>) {
        if is_bound {
            self.unbound_since = None;
        } else {
            if applied == Err(input::UNBOUND) {
                self.passage.unbound = self.passage.unbound.saturating_add(1);
            }
            if unbound(&mut self.unbound_since, Instant::now()) == Unbound::Fault {
                self.slot.fail(DesktopFault::Failed);
                log_lifecycle("guest_capture ended=geometry");
                self.end_capture();
                return;
            }
        }
        self.say_input(applied);
    }

    fn pointer(&mut self, aim: Aim, size: (u16, u16)) {
        let Some(geometry) = self.input_geometry() else {
            return;
        };
        let make = counted_input(&self.counts);
        let pixel = (aim.x, aim.y);
        let applied = self
            .input
            .pointer(geometry.as_ref(), pixel, aim.held, size, make);
        self.follow(geometry.is_some(), applied);
    }

    fn motion(&mut self, dx: i32, dy: i32, held: Held) {
        let Some(geometry) = self.input_geometry() else {
            return;
        };
        let make = counted_input(&self.counts);
        let applied = self.input.motion(geometry.as_ref(), dx, dy, held, make);
        self.follow(geometry.is_some(), applied);
    }

    fn wheel(&mut self, horizontal: i16, vertical: i16) {
        let Some(geometry) = self.input_geometry() else {
            return;
        };
        let make = counted_input(&self.counts);
        let applied = self
            .input
            .wheel(geometry.as_ref(), horizontal, vertical, make);
        self.follow(geometry.is_some(), applied);
    }

    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) {
        self.passage.keys = self.passage.keys.saturating_add(1);
        let Some(geometry) = self.input_geometry() else {
            return;
        };
        let make = counted_input(&self.counts);
        let applied = self.input.key(geometry.as_ref(), key, transition, make);
        self.follow(geometry.is_some(), applied);
    }

    fn say_input(&mut self, applied: Result<(), &'static str>) {
        if let Err(word) = applied {
            if !self.said_input {
                self.said_input = true;
                log_lifecycle(&format!("guest_input fault={word}"));
            }
        }
    }

    /// The desktop thread's end. A begin still waiting is withdrawn, since an end after it is
    /// the desktop thread taking it back; then the guest's capture ends.
    fn end(&mut self) {
        if let Some((ticket, _)) = self.pending.take() {
            self.mailbox.answer(ticket, Err(DesktopFault::Failed));
        }
        self.end_capture();
        self.say_passage();
    }

    /// Says once, as a session ends, how far its pointers and keys got.
    fn say_passage(&mut self) {
        let queued = self.mailbox.passage();
        let counts = std::mem::take(&mut *self.counts.borrow_mut());
        let mut passage = std::mem::take(&mut self.passage);
        passage.posted = queued.posted;
        passage.withdrawn = queued.withdrawn;
        passage.keys_withdrawn = queued.keys_withdrawn;
        passage.motions = queued.motions;
        passage.merged = queued.merged;
        passage.wheels = queued.wheels;
        passage.statuses = counts.statuses;
        passage.presses = counts.presses;
        if std::mem::take(&mut self.begun) || passage != Passage::default() {
            log_lifecycle(&passage.line());
        }
    }

    /// Lets the guest's input (its buttons and keys) go, restores `showsCursor = YES`, and stops
    /// its capture.
    fn end_capture(&mut self) {
        let released = self.input.release();
        self.say_input(released);
        self.cursor = None;
        // A capture already stopping stays where it is, for `advance_stop` to release.
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Running { capture, .. } => {
                // Always restore ScreenCaptureKit cursor visibility before stopping capture.
                capture.set_cursor_visible(true);
                self.stop_capture(capture);
            }
            stage => self.stage = stage,
        }
    }

    fn stop_capture(&mut self, capture: Capture) {
        capture.mark_stopping();
        let capture = match stop_step(capture.phase(), false, false) {
            StopStep::Release => match capture.release() {
                Ok(()) => {
                    self.stage = Stage::Idle;
                    return;
                }
                Err(capture) => capture,
            },
            StopStep::Wait | StopStep::Late => capture,
        };
        capture.stop();
        self.stage = Stage::Stopping {
            capture,
            since: Instant::now(),
            late: false,
        };
    }

    /// Advances a capture that is stopping; any other stage is left as it is.
    fn advance_stop(&mut self) {
        let stage = std::mem::replace(&mut self.stage, Stage::Idle);
        let Stage::Stopping {
            capture,
            since,
            late,
        } = stage
        else {
            self.stage = stage;
            return;
        };
        let step = stop_step(capture.phase(), since.elapsed() >= STOP_LATE, late);
        self.stage = match step {
            StopStep::Release => match capture.release() {
                Ok(()) => Stage::Idle,
                Err(capture) => Stage::Stopping {
                    capture,
                    since,
                    late,
                },
            },
            StopStep::Wait => Stage::Stopping {
                capture,
                since,
                late,
            },
            StopStep::Late => {
                log_lifecycle("guest_capture stop=unconfirmed");
                Stage::Stopping {
                    capture,
                    since,
                    late: true,
                }
            }
        };
    }

    /// Whether the guest's capture no longer stands in an owner's session's way.
    fn has_let_go(&self) -> bool {
        matches!(self.stage, Stage::Idle | Stage::Stopping { late: true, .. })
    }

    /// The host stops: nothing more is begun, and the guest's capture ends.
    fn close(&mut self) {
        self.mailbox.close();
        if let Some((ticket, _)) = self.pending.take() {
            self.mailbox.answer(ticket, Err(DesktopFault::Failed));
        }
        self.end();
    }
}

/// Makes the guest's input on the display of a geometry, counting into `counts`; none while
/// Accessibility is not granted.
fn counted_input(
    counts: &Counted,
) -> impl FnOnce(&Geometry) -> Result<Option<CountedInput>, &'static str> + '_ {
    move |geometry| {
        let input = DesktopInput::new(geometry)?;
        Ok(input.map(|input| CountedInput {
            input,
            counts: Rc::clone(counts),
        }))
    }
}

fn display_online(display: u32) -> bool {
    let (mut width, mut height) = (0, 0);
    // SAFETY: plain numbers out; callable from any thread.
    unsafe { rdx_desktop_display_pixels(display, &mut width, &mut height) == 1 }
}

/// A handle of the main thread's run-loop source, which a desktop thread signals.
struct Signal(NonNull<c_void>);

// SAFETY: CFRunLoopSourceSignal, CFRunLoopWakeUp and CFRelease may be called from any thread,
// and a signal after the main thread invalidated the source does nothing.
unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}

impl Signal {
    fn signal(&self) {
        unsafe { rdx_guest_wake_signal(self.0.as_ptr()) };
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        unsafe { rdx_guest_wake_release(self.0.as_ptr()) };
    }
}

/// This host's guest links: the guest-link host that mints and serves them, and the screen it
/// shares on the main thread. Main thread only.
pub(crate) struct GuestLinks {
    /// Polls `guest-direct-p2p.json` and drives `host.set_direct_p2p`. Dropped before `host`.
    p2p_setting: Option<crate::guest_p2p_setting::GuestP2pRunner>,
    /// Keeps Web Connect going on `host` (`crate::web_connect`). Dropped before `host`.
    web: Option<rdx_guest_link::web_runner::WebRunner>,
    /// Whether a browser's Web Connect session is open now, for the menu.
    web_session: Arc<AtomicBool>,
    /// Whether a Web Connect or Guest Link remote microphone is actively live.
    mic_active: Arc<AtomicBool>,
    host: Option<GuestHost>,
    mailbox: Arc<Mailbox>,
    /// Owned here, and freed only once the source that reaches it is invalidated.
    screen: NonNull<RefCell<GuestScreen>>,
    /// The main thread's handle of the source, if one could be made; without it the 20 ms
    /// tick turns the screen.
    wake: Option<NonNull<c_void>>,
    stopping: bool,
}

extern "C" fn perform(info: *mut c_void) {
    // SAFETY: the source is invalidated before the screen is freed.
    let screen = unsafe { &*info.cast::<RefCell<GuestScreen>>() };
    // The tick turns the screen too; a turn already under way has it.
    if let Ok(mut screen) = screen.try_borrow_mut() {
        screen.turn();
    }
}

/// What billing lists this computer as, for the links minted for it: its own name only while
/// name sharing, which this host reads from the installed channel, is on. Off, a setting that
/// cannot be read and a name that cannot be read all send nothing, which billing lists as the
/// fixed "Unnamed computer", never the system's name. Read once, as the guest-link host starts.
fn listed_name() -> String {
    use rdx_session::{lan::name_sharing, peer_name::Sharing};
    match name_sharing::sharing(name_sharing::setting(), name_sharing::local) {
        Sharing::Share(name) => name,
        Sharing::Withhold | Sharing::Unavailable => String::new(),
    }
}

impl GuestLinks {
    /// Starts serving guest links on `control`. Main thread. `occupied` is the host's
    /// occupancy mark; `on_state` is told what the host holds of guest links.
    pub(crate) fn start(
        control: &HostControl,
        occupied: Arc<AtomicBool>,
        mic: Arc<MicAllowing>,
        on_state: OnState,
    ) -> Self {
        let mailbox = Arc::new(Mailbox::new());
        let slot = Arc::new(Slot::default());
        let screen = Box::new(RefCell::new(GuestScreen {
            mailbox: Arc::clone(&mailbox),
            slot: Arc::clone(&slot),
            owner: Arc::clone(&occupied),
            stage: Stage::Idle,
            pending: None,
            cursor: None,
            input: GuestInput::new(),
            said_input: false,
            unbound_since: None,
            passage: Passage::default(),
            counts: Counted::default(),
            begun: false,
        }));
        let screen = NonNull::from(Box::leak(screen));
        // SAFETY: main thread; `screen` outlives the source, which Drop invalidates first.
        let wake = NonNull::new(unsafe { rdx_guest_wake_create(screen.as_ptr().cast(), perform) });
        match wake.and_then(|wake| NonNull::new(unsafe { rdx_guest_wake_retain(wake.as_ptr()) })) {
            Some(signal) => {
                let signal = Signal(signal);
                let _ = mailbox.waker.set(Box::new(move || signal.signal()));
            }
            None => log_lifecycle("guest_wake create=failed"),
        }
        let desktop_mailbox = Arc::clone(&mailbox);
        let mic_active = Arc::new(AtomicBool::new(false));
        let desktop_mic = Arc::clone(&mic);
        let desktop_mic_active = Arc::clone(&mic_active);
        let start: Start = Box::new(move || {
            let plan_key = rdx_guest_link::built_in_key().map_err(GuestOpenRefusal::from)?;
            let owner = Arc::clone(&occupied);
            let config = ServiceConfig {
                plan_key,
                clock: rdx_guest_link::system_clock(),
                owner_session: Arc::new(move || owner.load(Ordering::Acquire)),
                // Only a link minted for billing sends it, to billing's list of links.
                host_name: listed_name(),
            };
            let desktop: Box<dyn SharedDesktop> = Box::new(MacDesktop {
                mailbox: Arc::clone(&desktop_mailbox),
                slot: Arc::clone(&slot),
                given: 0,
                sound: None,
                mic: Arc::clone(&desktop_mic),
                mic_active: Arc::clone(&desktop_mic_active),
            });
            Ok((config, desktop))
        });
        // Only the RDX CLI or RDX Interface helper of this host's own team is answered (`asker`).
        let web_session = Arc::new(AtomicBool::new(false));
        let host = match GuestHost::start(start, on_state) {
            Ok(host) => {
                #[cfg(feature = "direct-audio")]
                mic.attach_web_mic(host.web_mic_setter());
                #[cfg(not(feature = "direct-audio"))]
                host.set_web_mic(false);
                control.serve_guest_links(asker::checked(host.deliverer()));
                Some(host)
            }
            Err(_) => {
                log_lifecycle("guest_links start=failed");
                control.serve_guest_links(asker::checked(|request| {
                    let _ = request.refuse(GuestOpenRefusal::HostStartFailed);
                }));
                None
            }
        };
        let web = host.as_ref().and_then(|host| {
            let serve = host.web_server();
            let shown = Arc::clone(&web_session);
            crate::web_connect::start(
                control.instance().clone(),
                Box::new(serve),
                Box::new(|| Some(listed_name()).filter(|name| !name.is_empty())),
                Box::new(move |presence| shown.store(presence.session, Ordering::Release)),
            )
        });
        if host.is_some() && web.is_none() {
            log_lifecycle("web_connect start=failed");
        }
        let p2p_setting = host.as_ref().and_then(|host| {
            crate::guest_p2p_setting::GuestP2pRunner::start(
                control.instance().clone(),
                Box::new(host.direct_p2p_setter()),
            )
        });
        if host.is_some() && p2p_setting.is_none() {
            log_lifecycle("guest_p2p_setting start=failed");
        }
        Self {
            p2p_setting,
            web,
            web_session,
            mic_active,
            host,
            mailbox,
            screen,
            wake,
            stopping: false,
        }
    }

    /// Whether a browser's Web Connect session is open now.
    pub(crate) fn web_session(&self) -> bool {
        self.web_session.load(Ordering::Acquire)
    }

    /// Whether a Web Connect or Guest Link remote microphone is actively live.
    pub(crate) fn mic_active(&self) -> bool {
        self.mic_active.load(Ordering::Acquire)
    }

    fn screen(&self) -> &RefCell<GuestScreen> {
        // SAFETY: freed only in Drop.
        unsafe { self.screen.as_ref() }
    }

    /// One turn of the screen, from the host's tick. Main thread.
    pub(crate) fn turn(&self) {
        if let Ok(mut screen) = self.screen().try_borrow_mut() {
            screen.turn();
        }
    }

    /// Whether a guest's capture still stands in an owner's session's way.
    pub(crate) fn holds_screen(&self) -> bool {
        self.screen()
            .try_borrow()
            .map_or(true, |screen| !screen.has_let_go())
    }

    /// The host stops: every link is turned off and the guest's capture ends. It does not
    /// wait; see [`GuestLinks::is_finished`].
    pub(crate) fn stop(&mut self) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.mic_active.store(false, Ordering::Release);
        if let Ok(mut screen) = self.screen().try_borrow_mut() {
            screen.close();
        }
        // The setting runner and Web Connect stop before the guest-link host goes.
        if let Some(p2p_setting) = &self.p2p_setting {
            p2p_setting.stop();
        }
        if let Some(web) = &self.web {
            web.stop();
        }
        if let Some(host) = &self.host {
            host.stop();
        }
    }

    /// Whether the guest-link host has ended and the guest's capture is let go.
    pub(crate) fn is_finished(&self) -> bool {
        self.host.as_ref().is_none_or(GuestHost::is_finished) && !self.holds_screen()
    }
}

impl Drop for GuestLinks {
    fn drop(&mut self) {
        self.mailbox.close();
        if let Some(wake) = self.wake.take() {
            // SAFETY: main thread; after this the source calls nothing.
            unsafe {
                rdx_guest_wake_invalidate(wake.as_ptr());
                rdx_guest_wake_release(wake.as_ptr());
            }
        }
        // SAFETY: nothing reaches the screen any more. A capture that never finished keeps
        // its handle and context (`Capture` has no Drop).
        drop(unsafe { Box::from_raw(self.screen.as_ptr()) });
    }
}

extern "C" {
    fn rdx_video_installation_allowed() -> i32;
    fn rdx_desktop_capture_create(
        config: *const CaptureConfig,
        frame: extern "C" fn(*mut c_void, *const u8, usize, usize, usize, usize, i64),
        audio: Option<AudioCallback>,
        state: extern "C" fn(*mut c_void, CaptureState),
        context: *mut c_void,
        capture: *mut *mut c_void,
    ) -> u32;
    fn rdx_desktop_capture_set_pixel_callback(
        capture: *mut c_void,
        callback: extern "C" fn(*mut c_void, *mut c_void, i64) -> i32,
        context: *mut c_void,
    ) -> u32;
    fn rdx_desktop_capture_set_pixel_format(capture: *mut c_void, format: u32) -> u32;
    fn rdx_desktop_capture_nv12_preference() -> i32;
    fn rdx_desktop_capture_set_max_size(
        capture: *mut c_void,
        max_width: u32,
        max_height: u32,
    ) -> u32;
    fn rdx_desktop_capture_set_cursor_visible(capture: *mut c_void, visible: i32) -> u32;
    fn rdx_guest_cursor_keyword() -> i32;
    fn rdx_desktop_capture_set_frame_rate(capture: *mut c_void, fps: u32) -> u32;
    fn rdx_desktop_capture_begin(capture: *mut c_void) -> u32;
    fn rdx_desktop_capture_stop(capture: *mut c_void) -> u32;
    fn rdx_desktop_capture_snapshot(capture: *mut c_void, state: *mut CaptureState) -> u32;
    fn rdx_desktop_capture_get_geometry(capture: *mut c_void, geometry: *mut Geometry) -> u32;
    fn rdx_desktop_capture_release(capture: *mut c_void) -> u32;
    fn rdx_desktop_display_pixels(display_id: u32, width: *mut u32, height: *mut u32) -> i32;
    fn rdx_guest_wake_create(info: *mut c_void, perform: extern "C" fn(*mut c_void))
        -> *mut c_void;
    fn rdx_guest_wake_retain(wake: *mut c_void) -> *mut c_void;
    fn rdx_guest_wake_signal(wake: *mut c_void);
    fn rdx_guest_wake_invalidate(wake: *mut c_void);
    fn rdx_guest_wake_release(wake: *mut c_void);
}

// The guest video tests' pictures and decoder: the library's tests are not built into this binary.
// They are the Direct encoder's native test buffers and decoder, which a release host's native
// code does not have (`rdx_release_host`), so the tests that use them run on development alone.
#[cfg(all(test, not(rdx_release_host)))]
#[path = "guest_video/test_decoder.rs"]
mod test_decoder;

#[cfg(test)]
mod tests {
    #[cfg(not(rdx_release_host))]
    use super::test_decoder::{picture, Decoder, TestBuffer};
    use super::*;
    #[cfg(not(rdx_release_host))]
    use rdx_guest_link::VideoFrame;
    use std::sync::mpsc;

    const OWNER: DesktopFault = DesktopFault::OwnerSession;
    const FAILED: DesktopFault = DesktopFault::Failed;

    /// No guest is begun beside an owner's session, from a host the system does not let
    /// capture, or while the last guest's capture never stopped; one still stopping waits.
    #[test]
    fn a_guest_is_begun_only_with_no_owner_session_and_no_capture_left() {
        let never = || -> bool { panic!("the installation is asked only to start") };
        for (owner, stage, expected) in [
            (true, StageWord::Idle, BeginStep::Refuse(OWNER)),
            (true, StageWord::Stopping, BeginStep::Refuse(OWNER)),
            (true, StageWord::Late, BeginStep::Refuse(OWNER)),
            (false, StageWord::Stopping, BeginStep::Wait),
            (false, StageWord::Late, BeginStep::Refuse(FAILED)),
        ] {
            assert_eq!(
                begin_step(owner, stage, never),
                expected,
                "{owner} {stage:?}"
            );
        }
        assert_eq!(
            begin_step(false, StageWord::Idle, || true),
            BeginStep::Start
        );
        assert_eq!(
            begin_step(false, StageWord::Idle, || false),
            BeginStep::Refuse(FAILED)
        );
    }

    /// ScreenCaptureKit may still call a capture that is not idle or finished, so only those
    /// are released; one that never finishes is kept, and said late once.
    #[test]
    fn a_capture_is_released_only_idle_or_finished_and_kept_while_it_never_finishes() {
        for phase in [Some(PHASE_IDLE), Some(PHASE_FINISHED)] {
            for (past, was) in [(false, false), (true, false), (true, true)] {
                assert_eq!(stop_step(phase, past, was), StopStep::Release, "{phase:?}");
            }
        }
        for phase in [None, Some(1), Some(2), Some(3), Some(4), Some(5)] {
            assert_eq!(stop_step(phase, false, false), StopStep::Wait, "{phase:?}");
            assert_eq!(stop_step(phase, true, false), StopStep::Late, "{phase:?}");
            assert_eq!(stop_step(phase, true, true), StopStep::Wait, "{phase:?}");
        }
    }

    /// A capture the system stopped, failed or never showed a frame of ends the guest's
    /// screen; the same states while the host stops it do not.
    #[test]
    fn only_an_end_the_host_did_not_ask_for_fails_the_screen() {
        let state = |phase, outcome| CaptureState {
            phase,
            outcome,
            cleanup: 0,
        };
        assert!(!is_capture_fault(state(3, OUTCOME_ACTIVE), false));
        for outcome in 1..=4 {
            assert!(is_capture_fault(state(PHASE_FINISHED, outcome), false));
            assert!(!is_capture_fault(state(PHASE_FINISHED, outcome), true));
        }
        assert!(is_capture_fault(
            state(PHASE_FINISHED, OUTCOME_ACTIVE),
            false
        ));
        assert!(!is_capture_fault(
            state(PHASE_FINISHED, OUTCOME_ACTIVE),
            true
        ));
    }

    /// A guest's encoder says what it did in one line of fixed names and numbers.
    #[test]
    fn a_guest_encoder_says_what_it_did_in_one_line() {
        let stats = EncoderStats {
            encoded: 120,
            key_frames: 2,
            dropped: 3,
            sessions: 1,
            encode_p50_us: 4100,
            encode_p90_us: 6200,
            encode_max_us: 9000,
            companion: true,
            codec: Some(EncoderCodec::Hevc),
            ..EncoderStats::default()
        };
        assert_eq!(
            video_line(&stats),
            "guest_video frames=120 keys=2 dropped=3 sessions=1 encode_us=4100/6200/9000 \
             companion=1 codec=hevc"
        );
        let unused = video_line(&EncoderStats::default());
        assert!(unused.ends_with(" companion=0 codec=none"), "{unused}");
    }

    /// A capture-like frame of `width` x `height` from `seed`, as the capture callback keeps it.
    #[cfg(not(rdx_release_host))]
    fn frame(width: u16, height: u16, seed: u32) -> Frame {
        let sample = TestBuffer::new(width, height, &picture(width, height, seed));
        // SAFETY: the test buffer is live for the call; the retain outlives it.
        unsafe { PixelBuffer::retain(sample.raw()) }.expect("an IOSurface-backed BGRA buffer")
    }

    #[cfg(not(rdx_release_host))]
    fn mac_desktop(slot: &Arc<Slot>) -> MacDesktop {
        MacDesktop {
            mailbox: Arc::new(Mailbox::new()),
            slot: Arc::clone(slot),
            given: 0,
            sound: None,
            mic: MicAllowing::new(),
            mic_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The session asks for JPEG pictures only while it is not in video, and goes back to them
    /// keeping the last picture they gave: so `picture` gives each newest frame once to the JPEG
    /// path, and a video source's `newest` sees every newest frame too, neither taking it from the
    /// other. A fault stands for both.
    #[test]
    #[cfg(not(rdx_release_host))]
    fn the_jpeg_path_and_the_video_source_each_see_every_newest_frame() {
        let slot = Slot::default();
        let mut given = 0;
        assert!(slot.newest().expect("no fault").is_none());
        slot.put(frame(4, 2, 1));
        let picture = slot
            .picture(&mut given)
            .expect("no fault")
            .expect("a picture");
        assert_eq!(
            (picture.width, picture.height, picture.rgba.len()),
            (4, 2, 32)
        );
        assert!(
            slot.picture(&mut given).expect("no fault").is_none(),
            "given once"
        );
        let (first, newest, _) = slot.newest().expect("no fault").expect("still there");
        assert_eq!(newest.width(), 4);
        slot.put(frame(6, 2, 2));
        let (second, newest, _) = slot.newest().expect("no fault").expect("the newer frame");
        assert!(second > first);
        assert_eq!(newest.width(), 6);
        let picture = slot
            .picture(&mut given)
            .expect("no fault")
            .expect("the newer frame");
        assert_eq!(picture.width, 6, "the video source took nothing from it");
        slot.fail(OWNER);
        assert_eq!(slot.newest().err(), Some(OWNER));
        assert_eq!(slot.picture(&mut given).err(), Some(OWNER));
    }

    /// The capture's frame is dated when it entered the slot, not when it was last looked at, so a
    /// later frame carries its own arrival and a look at the newest again gives the same one.
    #[test]
    #[cfg(not(rdx_release_host))]
    fn a_frame_keeps_the_moment_it_arrived_in_the_slot() {
        let slot = Slot::default();
        let before = Instant::now();
        slot.put(frame(4, 2, 1));
        let after = Instant::now();
        let (_, _, first) = slot.newest().expect("no fault").expect("a frame");
        assert!((before..=after).contains(&first));
        let (_, _, again) = slot.newest().expect("no fault").expect("a frame");
        assert_eq!(again, first);
        let before_second = Instant::now();
        slot.put(frame(6, 2, 2));
        let (_, _, second) = slot.newest().expect("no fault").expect("the newer frame");
        assert!(second >= before_second);
        slot.reset();
        assert!(slot.newest().expect("no fault").is_none());
    }

    /// Every sample the capture delivers becomes the newest frame by a retain of its own buffer,
    /// and the capture is told to copy none of its bytes; each wakes the session that watches,
    /// until that session ends. A capture that is stopping keeps nothing.
    #[test]
    #[cfg(not(rdx_release_host))]
    fn a_captured_sample_is_kept_without_a_copy_and_wakes_the_session() {
        let slot = Arc::new(Slot::default());
        let mut desktop = mac_desktop(&slot);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&wakes);
        desktop.watch(FrameWake::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        let context = CaptureContext {
            slot: Arc::clone(&slot),
            stopping: AtomicBool::new(false),
            sound: None,
        };
        let deliver = |width: u16| {
            let sample = TestBuffer::new(width, 2, &picture(width, 2, 0));
            let context = std::ptr::from_ref(&context).cast_mut().cast();
            on_pixels(context, sample.raw(), 0)
        };
        let newest_width = || {
            slot.newest()
                .expect("no fault")
                .map(|(_, frame, _)| frame.width())
        };
        assert_eq!(deliver(4), 0, "the capture copies no bytes of the sample");
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        // The sample's buffer was let go by the capture; the frame kept its own.
        let shown = desktop.picture().expect("no fault").expect("a picture");
        assert_eq!((shown.width, newest_width()), (4, Some(4)));
        assert_eq!(deliver(6), 0);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        desktop.end();
        assert_eq!(deliver(8), 0);
        assert_eq!(newest_width(), Some(8));
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            2,
            "an ended session is not woken"
        );
        context.stopping.store(true, Ordering::Release);
        assert_eq!(deliver(10), 0);
        assert_eq!(newest_width(), Some(8), "a stopping capture keeps nothing");
    }

    #[cfg(not(rdx_release_host))]
    fn encode_video(
        video: &mut dyn VideoSource,
        size: (u16, u16),
        codec: VideoCodec,
        key: bool,
    ) -> Result<Option<VideoFrame>, VideoFault> {
        video.submit(size, codec, key)?;
        loop {
            match video.poll() {
                rdx_guest_link::VideoPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                rdx_guest_link::VideoPoll::Dropped => return Ok(None),
                rdx_guest_link::VideoPoll::Frame(frame) => return Ok(Some(frame)),
                rdx_guest_link::VideoPoll::Failed => return Err(VideoFault::Failed),
            }
        }
    }

    /// A Mac's video source offers H.264 and HEVC, latches the capture's newest frame (a newer one
    /// replaces it; it stays latched when nothing newer came) and codes it at the size the session
    /// asks for: a key frame when asked, a delta when not, and a key frame of the new codec when
    /// the codec changes. It fails with the screen.
    #[test]
    #[cfg(not(rdx_release_host))]
    fn a_mac_video_source_codes_the_newest_frame_at_the_size_asked() {
        let slot = Arc::new(Slot::default());
        let mut video = mac_desktop(&slot)
            .video()
            .expect("this Mac has a hardware H.264 encoder");
        assert_eq!(video.codecs(), Codec::H264.bit() | Codec::Hevc.bit());
        assert_eq!(video.latch(), Ok(None), "no frame yet");
        slot.put(frame(322, 182, 0));
        let latched = video.latch().expect("a frame").expect("latched");
        assert_eq!(
            (latched.width, latched.height, latched.is_new),
            (322, 182, true)
        );
        slot.put(frame(642, 362, 1));
        let latched = video.latch().expect("a frame").expect("latched");
        assert_eq!(
            (latched.width, latched.height, latched.is_new),
            (642, 362, true)
        );
        let h264 = Decoder::h264();
        for key in [true, false, true] {
            let unit = encode_video(video.as_mut(), (320, 180), VideoCodec::H264, key);
            let unit = unit.expect("it encodes").expect("a frame");
            assert_eq!(unit.key, key);
            if key {
                h264.assert_key_frame(&unit.annex_b);
            } else {
                h264.assert_delta(&unit.annex_b);
            }
            h264.assert_decodes_as(&unit.annex_b, 320, 180);
        }
        let still = video.latch().expect("a frame").expect("still latched");
        assert_eq!((still.width, still.is_new), (642, false));
        let hevc = Decoder::hevc();
        let unit = encode_video(video.as_mut(), (640, 360), VideoCodec::Hevc, false);
        let unit = unit.expect("it encodes").expect("a frame");
        assert!(unit.key, "the first frame in HEVC");
        hevc.assert_key_frame(&unit.annex_b);
        hevc.assert_decodes_as(&unit.annex_b, 640, 360);
        slot.fail(OWNER);
        assert_eq!(video.latch(), Err(VideoFault::Failed));
    }

    pub(super) fn pointer(x: u16, y: u16, down: bool) -> Pointer {
        Pointer { x, y, down }
    }

    pub(super) const SIZE: (u16, u16) = (101, 11);

    pub(super) const A: u16 = 0x04;

    pub(super) fn key_of(usage: u16) -> PhysicalKey {
        PhysicalKey::new(usage).unwrap()
    }

    /// A pointer that finds the display's geometry unreadable is dropped while that lasts less
    /// than a second, as a display does while it changes; past that the capture no longer
    /// follows its display, and the guest's session ends as the screen's fault. Geometry that
    /// comes back starts the second again.
    #[test]
    fn pointers_with_no_display_geometry_end_the_session_only_once_a_second_has_passed() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut lost = None;
        assert_eq!(unbound(&mut lost, at(0)), Unbound::Drop);
        assert_eq!(unbound(&mut lost, at(999)), Unbound::Drop);
        assert_eq!(unbound(&mut lost, at(1000)), Unbound::Fault);
        let mut lost = None;
        assert_eq!(unbound(&mut lost, at(0)), Unbound::Drop);
        lost = None;
        assert_eq!(unbound(&mut lost, at(1500)), Unbound::Drop);
        assert_eq!(unbound(&mut lost, at(2499)), Unbound::Drop);
        assert_eq!(unbound(&mut lost, at(2500)), Unbound::Fault);
    }

    /// The main thread as a test plays it: told of every ask by the mailbox's wake.
    fn woken(mailbox: &Mailbox) -> mpsc::Receiver<()> {
        let (woke, wakes) = mpsc::channel();
        let woke = Mutex::new(woke);
        assert!(mailbox
            .waker
            .set(Box::new(move || {
                let _ = woke.lock().unwrap().send(());
            }))
            .is_ok());
        wakes
    }

    /// A begin is answered by the main thread's answer to it and by nothing else: an answer
    /// that came again for an earlier begin does not answer a later one. A host that stops
    /// answers every begin and ask at once.
    #[test]
    fn a_begin_takes_only_its_own_answer_and_a_stopping_host_answers_at_once() {
        let mailbox = Arc::new(Mailbox::new());
        let wakes = woken(&mailbox);
        let asking = Arc::clone(&mailbox);
        let begun = std::thread::spawn(move || asking.begin(None));
        wakes.recv().unwrap();
        let [Ask::Begin(ticket, _)] = mailbox.take()[..] else {
            panic!("one begin");
        };
        mailbox.answer(ticket, Err(OWNER));
        assert_eq!(begun.join().unwrap(), Err(OWNER));
        // The earlier begin's answer again, waiting when the next begin looks.
        mailbox.answer(ticket, Ok(()));

        let asking = Arc::clone(&mailbox);
        let begun = std::thread::spawn(move || asking.begin(None));
        wakes.recv().unwrap();
        mailbox.close();
        assert_eq!(begun.join().unwrap(), Err(FAILED));
        assert_eq!(mailbox.begin(None), Err(FAILED));
        assert_eq!(mailbox.post(Ask::End), Err(FAILED));
    }

    /// A session's end takes back the pointers, movements, wheels and keys the main thread has
    /// not taken yet, so none is posted to the screen after the session ended; the main thread's
    /// end lets go of the buttons and the keys it holds.
    #[test]
    fn the_end_of_a_session_takes_back_the_input_not_yet_taken() {
        let mailbox = Arc::new(Mailbox::new());
        let mut desktop = MacDesktop {
            mailbox: Arc::clone(&mailbox),
            slot: Arc::new(Slot::default()),
            given: 0,
            sound: None,
            mic: MicAllowing::new(),
            mic_active: Arc::new(AtomicBool::new(false)),
        };
        desktop.point(pointer(1, 0, true), SIZE).unwrap();
        let aim = Aim {
            x: 1,
            y: 0,
            held: Held::from_down(true),
        };
        assert_eq!(mailbox.take(), vec![Ask::Pointer(aim, SIZE)]);
        desktop.point(pointer(2, 0, false), SIZE).unwrap();
        desktop.queue_motion(4, -4, Held::NONE).unwrap();
        desktop.queue_wheel(0, 40).unwrap();
        desktop.key(key_of(A), KeyTransition::Down).unwrap();
        desktop.point(pointer(3, 0, true), SIZE).unwrap();
        desktop.key(key_of(A), KeyTransition::Up).unwrap();
        desktop.end();
        assert_eq!(mailbox.take(), vec![Ask::End]);
        // The session's line tells the six taken back, two of them keys, from the one the main
        // thread took.
        let queued = Queued {
            posted: 3,
            withdrawn: 6,
            keys_withdrawn: 2,
            motions: 1,
            merged: 0,
            wheels: 1,
        };
        assert_eq!(mailbox.passage(), queued);
        assert_eq!(mailbox.passage(), Queued::default());
    }

    /// A desktop that applies the pointer says so, and hands a guest's button set, movement and
    /// wheel to the main thread as themselves: the secondary and middle buttons are bits 1 and 2
    /// here, not the DOM's button numbers.
    #[test]
    fn a_desktop_hands_the_guests_buttons_movement_and_wheel_on_as_themselves() {
        use rdx_guest_link::Buttons;
        let mailbox = Arc::new(Mailbox::new());
        let mut desktop = MacDesktop {
            mailbox: Arc::clone(&mailbox),
            slot: Arc::new(Slot::default()),
            given: 0,
            sound: None,
            mic: MicAllowing::new(),
            mic_active: Arc::new(AtomicBool::new(false)),
        };
        assert!(desktop.applies_pointer());
        let secondary = Held::from_bits(Buttons::SECONDARY.bits());
        let both = Held::from_bits(Buttons::SECONDARY.bits() | Buttons::MIDDLE.bits());
        let at = ButtonPointer {
            x: 3,
            y: 4,
            buttons: Buttons::SECONDARY,
        };
        desktop.pointer(at, SIZE).unwrap();
        let drag = Motion::new(5, -3, Buttons::new(0b110).unwrap()).unwrap();
        desktop.motion(drag).unwrap();
        desktop.wheel(Wheel::new(-2, 7).unwrap()).unwrap();
        let aim = Aim {
            x: 3,
            y: 4,
            held: secondary,
        };
        assert_eq!(
            mailbox.take(),
            vec![
                Ask::Pointer(aim, SIZE),
                queued(secondary, 5, -3, both),
                Ask::Wheel {
                    horizontal: -2,
                    vertical: 7
                },
            ]
        );
    }

    /// A movement as the desktop thread hands it in, before the mailbox stamps it.
    fn motion(dx: i32, dy: i32, held: Held) -> Ask {
        let from = Held::NONE;
        Ask::Motion { dx, dy, from, held }
    }

    /// A movement as it is queued, moving as a drag of `from`.
    fn queued(from: Held, dx: i32, dy: i32, held: Held) -> Ask {
        Ask::Motion { dx, dy, from, held }
    }

    /// A guest's movement asked while the last ask waiting is a movement with the same
    /// buttons, changing none, is added into it, with sums that are exact and stay within what one native
    /// motion may carry; buttons that differ, another ask (a wheel or a key) between, or a sum past the limit
    /// start an ask of their own.
    #[test]
    fn adjacent_movements_with_the_same_buttons_become_one_ask_with_their_exact_sums() {
        let mailbox = Mailbox::new();
        let primary = Held::from_down(true);
        let limit = MOTION_LIMIT;
        for ask in [
            motion(3, -4, Held::NONE),
            motion(5, 6, Held::NONE),
            motion(1, 1, primary),
            Ask::Wheel {
                horizontal: 1,
                vertical: 2,
            },
            motion(2, 2, primary),
            motion(limit - 1, 0, primary),
            motion(0, -limit, primary),
            motion(1, 0, primary),
            motion(1, 0, primary),
            Ask::Key(key_of(A), KeyTransition::Down),
            motion(7, 0, primary),
        ] {
            mailbox.post(ask).unwrap();
        }
        assert_eq!(
            mailbox.take(),
            [
                queued(Held::NONE, 8, 2, Held::NONE),
                queued(Held::NONE, 1, 1, primary),
                Ask::Wheel {
                    horizontal: 1,
                    vertical: 2,
                },
                queued(primary, 2, 2, primary),
                queued(primary, limit, -limit, primary),
                queued(primary, 1, 0, primary),
                Ask::Key(key_of(A), KeyTransition::Down),
                queued(primary, 7, 0, primary),
            ]
        );
        let queued = Queued {
            motions: 9,
            merged: 3,
            wheels: 1,
            ..Queued::default()
        };
        assert_eq!(mailbox.passage(), queued);
    }

    /// A movement is added into the one waiting only when that one changes no button: one
    /// that presses or lets go moves first as a drag of the buttons held before it, so a
    /// movement added into it would be posted with the wrong buttons. The buttons the last
    /// input left held count across the main thread's take, and are none again once a
    /// session ends or begins.
    #[test]
    fn a_movement_is_added_only_into_a_waiting_one_that_changes_no_button() {
        let mailbox = Arc::new(Mailbox::new());
        let wakes = woken(&mailbox);
        let primary = Held::from_down(true);
        let moves = |asks: Vec<Ask>| -> Vec<Option<(i32, Held)>> {
            asks.into_iter()
                .map(|ask| match ask {
                    Ask::Motion { dx, held, .. } => Some((dx, held)),
                    _ => None,
                })
                .collect()
        };
        let post = |dx, held| mailbox.post(motion(dx, 0, held)).unwrap();
        // Moved, then pressed; then dragged.
        post(5, primary);
        post(100, primary);
        post(1, primary);
        assert_eq!(
            moves(mailbox.take()),
            [Some((5, primary)), Some((101, primary))]
        );
        // Moved, then let go (the press counts across the take); then moved.
        post(5, Held::NONE);
        post(200, Held::NONE);
        assert_eq!(
            moves(mailbox.take()),
            [Some((5, Held::NONE)), Some((200, Held::NONE))]
        );
        // A session that ends holding a button: the next one starts from none.
        post(0, primary);
        mailbox.end().unwrap();
        post(1, primary);
        post(2, primary);
        assert_eq!(
            moves(mailbox.take()),
            [None, Some((1, primary)), Some((2, primary))]
        );
        // A session that begins starts from none too.
        while wakes.try_recv().is_ok() {}
        let asking = Arc::clone(&mailbox);
        let begun = std::thread::spawn(move || asking.begin(None));
        wakes.recv().unwrap();
        let [Ask::Begin(ticket, _)] = mailbox.take()[..] else {
            panic!("one begin");
        };
        mailbox.answer(ticket, Ok(()));
        assert_eq!(begun.join().unwrap(), Ok(()));
        post(1, primary);
        post(2, primary);
        assert_eq!(
            moves(mailbox.take()),
            [Some((1, primary)), Some((2, primary))]
        );
    }

    /// A movement added into one already waiting needs no room, so it never waits for the
    /// main thread, even with the queue full.
    #[test]
    fn a_movement_added_into_one_waiting_does_not_wait_for_room() {
        let mailbox = Mailbox::new();
        for _ in 1..ASKS {
            let wheel = Ask::Wheel {
                horizontal: 0,
                vertical: 1,
            };
            mailbox.post(wheel).unwrap();
        }
        mailbox.post(motion(1, 0, Held::NONE)).unwrap();
        assert_eq!(mailbox.post(motion(2, 0, Held::NONE)), Ok(()));
        let asks = mailbox.take();
        assert_eq!(asks.len(), ASKS);
        assert_eq!(asks.last(), Some(&queued(Held::NONE, 3, 0, Held::NONE)));
    }

    /// Movement handed through a queue that fills, with a main thread taking as it is woken,
    /// reaches it whole: the sums taken are the sums sent, and no ask taken carries more than
    /// one native motion may.
    #[test]
    fn a_guests_movement_reaches_the_main_thread_whole_through_a_full_queue() {
        let mailbox = Arc::new(Mailbox::new());
        let wakes = woken(&mailbox);
        let sent: Vec<_> = (0..ASKS * 6)
            .map(|index| {
                let held = Held::from_down(index / 3 % 2 == 0);
                let index = i32::try_from(index).unwrap();
                motion(6000 - index * 7, index % 11 - 5, held)
            })
            .collect();
        let sum = |asks: &[Ask]| {
            asks.iter().fold((0_i64, 0_i64), |(x, y), ask| match ask {
                Ask::Motion { dx, dy, .. } => (x + i64::from(*dx), y + i64::from(*dy)),
                other => panic!("{other:?}"),
            })
        };
        let expected = sum(&sent);
        // Every post wakes the main thread once, whether it queued an ask or added into one.
        let mut wakes_left = sent.len();
        let posting = Arc::clone(&mailbox);
        let poster = std::thread::spawn(move || {
            for ask in sent {
                posting.post(ask).unwrap();
            }
        });
        let mut taken = Vec::new();
        while wakes_left > 0 {
            wakes.recv().unwrap();
            wakes_left -= 1;
            let asks = mailbox.take();
            assert!(asks.len() <= ASKS);
            taken.extend(asks);
        }
        poster.join().unwrap();
        assert_eq!(sum(&taken), expected);
        assert!(taken.iter().all(|ask| matches!(ask,
            Ask::Motion { dx, dy, .. } if dx.abs() <= MOTION_LIMIT && dy.abs() <= MOTION_LIMIT)));
    }

    /// Every kind of input the main thread takes with no guest capture running is counted as
    /// taken and dropped, never posted.
    #[test]
    fn input_taken_with_no_capture_running_is_counted_and_dropped() {
        let mut screen = screen_holding(|capture| Stage::Running {
            capture,
            display: Some(1),
        });
        assert!(held_capture(&mut screen).is_some());
        let aim = Aim {
            x: 0,
            y: 0,
            held: Held::NONE,
        };
        for ask in [
            Ask::Pointer(aim, SIZE),
            motion(1, 1, Held::NONE),
            Ask::Wheel {
                horizontal: 0,
                vertical: 1,
            },
            Ask::Key(key_of(A), KeyTransition::Down),
        ] {
            screen.mailbox.post(ask).unwrap();
        }
        screen.turn();
        let passage = &screen.passage;
        assert_eq!((passage.taken, passage.idle, passage.keys), (4, 4, 1));
    }

    /// A capture whose native side is never called, and the screen that holds it.
    fn untouched_capture(slot: &Arc<Slot>) -> Capture {
        let context = Box::new(CaptureContext {
            slot: Arc::clone(slot),
            stopping: AtomicBool::new(false),
            sound: None,
        });
        Capture {
            handle: NonNull::dangling(),
            context: NonNull::from(Box::leak(context)),
        }
    }

    fn screen_holding(stage: impl FnOnce(Capture) -> Stage) -> GuestScreen {
        let slot = Arc::new(Slot::default());
        GuestScreen {
            mailbox: Arc::new(Mailbox::new()),
            stage: stage(untouched_capture(&slot)),
            slot,
            owner: Arc::new(AtomicBool::new(false)),
            pending: None,
            cursor: None,
            input: GuestInput::new(),
            said_input: false,
            unbound_since: None,
            passage: Passage::default(),
            counts: Counted::default(),
            begun: false,
        }
    }

    /// The capture the screen still holds, which the test lets go of.
    fn held_capture(screen: &mut GuestScreen) -> Option<Capture> {
        match std::mem::replace(&mut screen.stage, Stage::Idle) {
            Stage::Idle => None,
            Stage::Running { capture, .. } | Stage::Stopping { capture, .. } => {
                // SAFETY: made from a Box by `untouched_capture`, and nothing else holds it.
                drop(unsafe { Box::from_raw(capture.context.as_ptr()) });
                Some(capture)
            }
        }
    }

    /// Every turn advances a capture that is stopping. One that is running is left running:
    /// taken from the screen, it would never be stopped, it would go on filling the guest's
    /// pictures, and every pointer of the guest would find no capture and be dropped.
    #[test]
    fn a_turns_stop_step_leaves_a_running_capture_running() {
        let mut screen = screen_holding(|capture| Stage::Running {
            capture,
            display: Some(1),
        });
        screen.advance_stop();
        assert!(
            !screen.has_let_go(),
            "the screen let its running capture go"
        );
        assert!(matches!(screen.stage, Stage::Running { .. }));
        assert!(held_capture(&mut screen).is_some());
    }

    /// A session's end that finds its capture already stopping (an owner's session took the
    /// screen first) leaves it stopping: let go there, it would never be released, and an
    /// owner's session and the next guest would not wait for it.
    #[test]
    fn a_sessions_end_leaves_a_stopping_capture_stopping() {
        let mut screen = screen_holding(|capture| Stage::Stopping {
            capture,
            since: Instant::now(),
            late: false,
        });
        screen.end();
        assert!(
            !screen.has_let_go(),
            "the screen let its stopping capture go"
        );
        assert!(matches!(screen.stage, Stage::Stopping { .. }));
        assert!(held_capture(&mut screen).is_some());
    }

    /// Three queues' worth of a guest's pointers all reach the main thread, in order, and no
    /// take holds more than the queue's room.
    #[test]
    fn a_guests_pointers_all_arrive_in_order_through_the_bounded_queue() {
        let mailbox = Arc::new(Mailbox::new());
        let wakes = woken(&mailbox);
        let sent = ASKS * 3;
        let posting = Arc::clone(&mailbox);
        let poster = std::thread::spawn(move || {
            for x in 0..sent {
                let x = u16::try_from(x).unwrap();
                let aim = Aim {
                    x,
                    y: 0,
                    held: Held::NONE,
                };
                posting.post(Ask::Pointer(aim, SIZE)).unwrap();
            }
        });
        let mut taken = Vec::new();
        while taken.len() < sent {
            wakes.recv().unwrap();
            let asks = mailbox.take();
            assert!(asks.len() <= ASKS);
            taken.extend(asks);
        }
        poster.join().unwrap();
        let xs: Vec<_> = taken
            .iter()
            .map(|ask| match ask {
                Ask::Pointer(aim, _) => usize::from(aim.x),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(xs, (0..sent).collect::<Vec<_>>());
    }

    /// The direct input channel posts without blocking even past `ASKS` (coalescing trailing hover
    /// moves), withdraws prior queued unapplied input on `withdraw_input`, and leaves release
    /// events posted before `end` intact in the mailbox.
    #[test]
    fn direct_input_posts_without_blocking_and_preserves_releases_on_end() {
        let mailbox = Arc::new(Mailbox::new());
        let slot = Arc::new(Slot::default());
        let mut desktop = MacDesktop {
            mailbox: Arc::clone(&mailbox),
            slot: Arc::clone(&slot),
            given: 0,
            sound: None,
            mic: MicAllowing::new(),
            mic_active: Arc::new(AtomicBool::new(false)),
        };
        let mut direct = desktop
            .input_channel()
            .expect("MacDesktop provides direct input");
        for x in 0..(ASKS + 20) {
            let bp = ButtonPointer {
                x: u16::try_from(x).unwrap(),
                y: 5,
                buttons: rdx_guest_link::Buttons::NONE,
            };
            direct.pointer(bp, SIZE).expect("non-blocking direct post");
        }
        direct
            .key(key_of(A), KeyTransition::Down)
            .expect("key queued");
        direct.withdraw_input();
        direct
            .key(key_of(A), KeyTransition::Up)
            .expect("release queued after withdraw");
        direct.end();
        assert_eq!(
            mailbox.take(),
            vec![Ask::Key(key_of(A), KeyTransition::Up)],
            "withdraw_input clears queued presses while end() keeps release asks intact"
        );
    }

    /// 5K/6K displays scale proportionally within `MAX_VIDEO_SIDE` with even scaled dimensions,
    /// and `post_capture_size` no-ops on duplicate or default native `(0, 0)` requests.
    #[test]
    fn fit_native_preserves_aspect_ratio_and_capture_size_deduplicates() {
        assert_eq!(fit_native(3840, 2160), Some((3840, 2160)));
        assert_eq!(fit_native(5120, 2880), Some((4096, 2304)));
        assert_eq!(fit_native(6016, 3384), Some((4096, 2304)));
        assert_eq!(fit_native(3384, 6016), Some((2304, 4096)));
        assert_eq!(fit_native(0, 2160), None);

        let mailbox = Arc::new(Mailbox::new());
        mailbox.post_capture_size(0, 0);
        assert!(mailbox.take().is_empty(), "initial (0, 0) is a no-op");
        mailbox.post_capture_size(1920, 1080);
        mailbox.post_capture_size(1920, 1080);
        assert_eq!(mailbox.take(), vec![Ask::CaptureSize(1920, 1080)]);
        mailbox.post_capture_size(1920, 1080);
        assert!(mailbox.take().is_empty(), "unchanged size is a no-op");
        mailbox.post_capture_size(0, 0);
        mailbox.post_capture_size(0, 0);
        assert_eq!(mailbox.take(), vec![Ask::CaptureSize(0, 0)]);
    }

    /// `tune_macos_tcp_notsent_lowat` sets `TCP_NOTSENT_LOWAT` to 32 KiB on a real macOS TCP
    /// socket so kernel send buffers exert prompt backpressure.
    #[test]
    fn macos_tcp_socket_hook_sets_notsent_lowat() {
        use std::net::{TcpListener, TcpStream};
        use std::os::fd::AsRawFd;

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let stream = TcpStream::connect(addr).expect("loopback stream");
        tune_macos_tcp_notsent_lowat(stream.as_raw_fd());

        let mut actual: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `stream` is live and `actual` holds `size_of::<c_int>()` bytes.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                MACOS_TCP_NOTSENT_LOWAT,
                (&mut actual as *mut libc::c_int).cast::<libc::c_void>(),
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt TCP_NOTSENT_LOWAT");
        assert_eq!(actual, TCP_NOTSENT_LOWAT_BYTES);
    }

    /// `Mailbox::post_cursor_visible` coalesces repeated visibility toggles and `Mailbox::end`
    /// removes stale cursor asks so an ended session cannot leak `CursorVisible(false)` into the
    /// next session.
    #[test]
    fn cursor_visibility_asks_coalesce_and_clear_on_end() {
        let mailbox = Mailbox::new();
        mailbox.post_cursor_visible(false);
        mailbox.post_cursor_visible(true);
        mailbox.post_cursor_visible(false);
        assert_eq!(mailbox.take(), vec![Ask::CursorVisible(false)]);

        let (sender, _feed) = cursor_feed();
        mailbox.post_cursor_attach(sender);
        mailbox.post_cursor_visible(false);
        mailbox.end().expect("end");
        assert_eq!(mailbox.take(), vec![Ask::End]);
    }
}
