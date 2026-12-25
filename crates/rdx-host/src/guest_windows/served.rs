//! The running Windows host's guest links. Its one [`GuestHost`] answers the guest-link requests
//! its control pipe reads, and shares the primary display through [`WindowsDesktop`].
//!
//! Who may ask: a program of this account in this session, which is all the control pipe lets
//! in (`rdx_control`'s pipe checks), and only with a plan this build's key verifies. A Mac's
//! host also checks the asker's code against its own team's signature (`guest_mac/asker.rs`);
//! a Windows host makes no such check, since nothing signs a Windows development build.
//!
//! The guest-link service calls its [`SharedDesktop`] on a desktop thread of its own. DXGI
//! capture runs on a worker of its own and `SendInput` may be called from any thread, so the
//! desktop captures and posts the guest's input there itself, with no hop to the host's loop as
//! a Mac's main thread needs.
//!
//! One capture owner: the guest's capture and input are held in one [`Screen`] under a lock. A
//! guest is begun only while no owner's session holds the host, which is read under that lock.
//! As an owner's session is admitted, the host's loop marks the host held and then, under the
//! same lock, lets go of any button and keys the guest holds and stops its capture before the
//! owner's session starts a capture of its own; from then on every call of the desktop thread
//! finds the mark, and the guest's session ends as the owner's ([`DesktopFault::OwnerSession`]).
//!
//! The host's desktop preflight and a guest's capture take turns at the screen
//! ([`ScreenClaim`]): the host's loop starts no preflight while a guest holds it, and stops one
//! that runs as a guest begins, and the guest's capture tells the loop what a preflight would
//! (its desktop and whether input reaches it), so the host stays ready for its owner.
//!
//! A guest's video ([`WindowsVideo`]) is coded on the GPU by the Direct host's encoder. While the
//! session sends video the encoder is attached to the guest's capture, which hands it each new
//! duplication texture and copies no CPU picture; while it sends JPEG the encoder is detached and
//! stopped, and the capture copies CPU pictures as it did before guest video, at the JPEG rate.
//! An attached encoder also changes how capture recovers: in video the capture recreates a lost
//! duplication (a mode change, the lock screen, the secure desktop of a UAC prompt) as a Direct
//! session's does and makes no GDI picture, while in JPEG it recovers as before.
//!
//! The encoder belongs to the screen as the capture does. An owner's admission takes it out with
//! the capture, under the lock, and then, with no lock held and within the admission's wait,
//! destroys it: its thread is stopped and waited for, which closes its transform session and
//! frees the hardware's encoding session before the owner's session opens its own. A transform
//! that holds a frame it never gives back cannot be closed: the encoder leaves it open for the
//! life of the process, and the host says so (`guest_video close=left_open`), as it does when the
//! encoder could not be destroyed within the wait (`guest_video close=unconfirmed`).
//!
//! The guest of a link with sound, in a host built with `direct-audio`, hears the computer's sound
//! from process loopback ([`super::sound`]), opened when its session asks for it, right before the
//! begin, and kept beside the screen under a lock of its own. Wherever the guest's session lets go
//! (an owner's admission, its end, a refused begin, the host's stop) the sound is taken out too and
//! its capture stopped with no lock held, before an owner's session starts a capture of its own.
//!
//! An elevated host opens no link that grants input: a guest's pointer would reach windows of
//! administrators, which Windows keeps the account's other programs out of (User Interface
//! Privilege Isolation), and any of those programs could ask for such a link.

use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rdx_control::{
    guest::{GuestLinks as Held, GuestOpenRefusal},
    WindowsHostControl,
};
use rdx_guest_link::{
    control::{GuestHost, OnState, Start},
    cursor_feed, ButtonPointer, Buttons, CursorFeed, CursorKeyword, CursorSample, CursorSender,
    DesktopFault, FrameWake, Latched, Motion, Picture, Pointer, ServiceConfig, SessionSummary,
    SharedDesktop, VideoCodec, VideoFault, VideoRate, VideoSource, Wheel,
};
use rdx_input::{Action, Button, KeyTransition, PhysicalKey, Point};
use rdx_win_desktop::{
    direct_encoder::DirectEncoder, BgraFrame, BoundInput, Capture, DesktopError, DirectFeed,
    PublicDesktopIdentity,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    LoadCursorW, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT,
};

use super::video::{self, Ended, GuestVideo, VideoHandle};
use super::ScreenClaim;

#[cfg(feature = "direct-audio")]
use crate::guest_sound::GuestSound;
#[cfg(feature = "direct-audio")]
use rdx_guest_link::SoundFeed;

/// A host built without the Opus codec (`direct-audio`) shares no sound with its guests.
#[cfg(not(feature = "direct-audio"))]
enum GuestSound {}

/// The rate a guest's CPU pictures are copied at while its session sends JPEG. The guest-link
/// service asks for one every 40 ms, so a faster copy would read back frames nobody takes. An
/// attached video encoder sets the capture's rate itself while the session sends video
/// (`video::VIDEO_FRAMES_PER_SECOND`, through its frame-rate cap), and no CPU picture is copied
/// then.
const JPEG_FRAMES_PER_SECOND: u8 = 25;
/// How long an owner's admission waits for the guest's capture and input to be let go. Past it
/// the owner's session starts all the same, as on a Mac past its `STOP_LATE`, and the host says
/// so.
const LET_GO_WAIT: Duration = Duration::from_secs(6);
/// How long the destruction of an encoder the screen let go of waits for whatever else holds it
/// for a moment (the capture worker's turn, a call of the desktop thread) to let go. Within
/// [`LET_GO_WAIT`], with the encoder's own close after it.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// How long a guest's capture waits for a desktop preflight to let go of the screen: the host's
/// loop stops one within a tenth of a second of a guest's begin, and it ends at its next frame.
const CLAIM_WAIT: Duration = Duration::from_secs(3);
/// How often that wait looks.
const CLAIM_POLL: Duration = Duration::from_millis(20);
/// How long a host that stops waits for its guest-link host to end.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// How often that wait looks.
const STOP_POLL: Duration = Duration::from_millis(50);
/// File name of the detached Windows host's guest session summary log under its `logs` directory.
const GUEST_SESSION_LOG_FILE: &str = "guest-sessions.log";
/// Maximum size of [`GUEST_SESSION_LOG_FILE`] before rotating to `guest-sessions.log.1`.
const GUEST_SESSION_LOG_ROTATE_BYTES: u64 = 2 * 1024 * 1024;

/// What the host's loop and the guest's desktop thread share.
struct Shared {
    /// An owner's session holds the host, from its admission until it has ended, or the host
    /// stops. The guest-link service reads it before it lets a guest in, and the desktop
    /// thread under `screen`'s lock.
    owner: AtomicBool,
    /// The guest's capture and input while a guest's session runs.
    screen: Mutex<Option<Screen>>,
    /// A guest's session holds the screen, or is about to: from its begin until its end, or
    /// until its capture was let go. The host's loop starts no preflight meanwhile.
    holding: AtomicBool,
    /// The sound of the guest's session, for a link with sound on a host that captures it: from
    /// the session's ask for it, right before its begin, until its end. Kept apart from the
    /// screen, under a lock of its own that is never held while it stops.
    sound: Mutex<Option<GuestSound>>,
}

impl Shared {
    fn screen(&self) -> MutexGuard<'_, Option<Screen>> {
        self.screen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the guest's sound out and stops it once its lock is let go, and says whether there
    /// was one.
    fn stop_sound(&self) -> bool {
        let sound = self
            .sound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        sound.is_some()
    }

    /// Keeps the sound of the session about to begin, unless an owner's session holds the host,
    /// and says whether it kept it. The mark is read under the lock an owner's admission takes the
    /// sound out under, so a sound kept is one that admission finds, and one it would not find is
    /// stopped here. Whatever is not kept is stopped once the lock is let go.
    #[cfg(feature = "direct-audio")]
    fn keep_sound(&self, sound: GuestSound) -> bool {
        let (is_kept, stopped) = {
            let mut slot = self.sound.lock().unwrap_or_else(PoisonError::into_inner);
            if self.owner.load(Ordering::Acquire) {
                (false, Some(sound))
            } else {
                (true, slot.replace(sound))
            }
        };
        drop(stopped);
        is_kept
    }

    /// The screen of the guest's session, unless an owner's session holds the host or the
    /// capture is gone (including unrecoverable DXGI end while in video mode with `pixels_wanted=false`).
    /// Read with the lock held, so that an owner's admission waits for it.
    fn serving<'a>(&self, screen: &'a mut Option<Screen>) -> Result<&'a mut Screen, DesktopFault> {
        if self.owner.load(Ordering::Acquire) {
            return Err(DesktopFault::OwnerSession);
        }
        let screen = screen.as_mut().ok_or(DesktopFault::Failed)?;
        if screen.feed.has_ended() {
            return Err(DesktopFault::Failed);
        }
        Ok(screen)
    }

    /// Lets go of the guest's sound, input, video and capture, if a guest's session holds them,
    /// and says whether one did. The sound's capture is stopped and the encoder destroyed with no
    /// lock held.
    fn let_go(&self) -> bool {
        let had_sound = self.stop_sound();
        let ended = {
            let mut screen = self.screen();
            let ended = screen.take().map(Screen::end);
            if ended.is_some() {
                self.holding.store(false, Ordering::Release);
            }
            ended
        };
        let had_screen = ended.is_some();
        close_encoder(ended.flatten());
        had_sound || had_screen
    }

    /// Ends the guest's screen, if there is one: its capture stops under the lock, so that an
    /// owner's admission finds it stopped, and its encoder is destroyed once the lock is let go.
    fn end_screen(&self) {
        let encoder = {
            let mut screen = self.screen();
            screen.take().and_then(Screen::end)
        };
        close_encoder(encoder);
    }

    /// Starts the guest's capture, once a preflight let go of the screen, unless an owner's
    /// session holds the host by then.
    fn begin(&self) -> Result<(), DesktopFault> {
        // A capture whose session's end never came is let go before the next is made.
        self.end_screen();
        // Waited for with no lock held, so that an owner's admission does not wait for it.
        let Some(claim) = claim_screen() else {
            eprintln!("guest_capture start=busy");
            return Err(DesktopFault::Failed);
        };
        let mut screen = self.screen();
        if self.owner.load(Ordering::Acquire) {
            return Err(DesktopFault::OwnerSession);
        }
        match Screen::start(claim) {
            Ok(started) => {
                *screen = Some(started);
                eprintln!("guest_capture started");
                Ok(())
            }
            Err(error) => {
                eprintln!("guest_capture start=failed fault={error:?}");
                Err(DesktopFault::Failed)
            }
        }
    }
}

/// Destroys an encoder the screen let go of, with no lock held ([`video::close`]), and says so
/// when its transform session could not be closed or it could not be destroyed in time.
fn close_encoder(encoder: Option<Arc<DirectEncoder>>) {
    let Some(encoder) = encoder else {
        return;
    };
    match video::close(encoder, Instant::now() + CLOSE_WAIT) {
        Ended::Closed => {}
        Ended::LeftOpen(sessions) => {
            eprintln!("guest_video close=left_open sessions={sessions}");
        }
        Ended::StillHeld => eprintln!("guest_video close=unconfirmed"),
    }
}

/// The screen, once a preflight let go of it within [`CLAIM_WAIT`].
fn claim_screen() -> Option<ScreenClaim> {
    let deadline = Instant::now() + CLAIM_WAIT;
    loop {
        if let Some(claim) = ScreenClaim::try_take() {
            return Some(claim);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(CLAIM_POLL);
    }
}

/// One guest session's capture of the primary display, its video encoder while the session has
/// one, and its input once the guest pointed.
struct Screen {
    capture: Capture,
    feed: DirectFeed,
    /// The input bound to the duplication of this serial.
    input: Option<(u64, BoundInput)>,
    /// Whether this session's input fault was said.
    said_input: bool,
    video: Option<ScreenVideo>,
    /// Let go once the capture has stopped, as the screen is dropped.
    _claim: ScreenClaim,
}

/// The session's video encoder, attached to the screen's capture while the session sends video.
struct ScreenVideo {
    handle: VideoHandle,
    /// The encoder's count of textures when the capture was attached to it, as the session turned
    /// from JPEG to video; None while it sends JPEG, with the encoder detached.
    attached_at: Option<u64>,
    /// The session dropped its source while it sent video: the encoder, let go of and detached,
    /// kept only until the JPEG path has read back the frame it missed.
    dropped: Option<Arc<DirectEncoder>>,
}

/// What a turn back to JPEG leaves the JPEG path: the encoder, to read the screen back from when
/// it was handed a texture since it was attached, and to destroy when the session had dropped it.
struct JpegTurn {
    encoder: Arc<DirectEncoder>,
    is_fresh: bool,
    is_released: bool,
}

impl JpegTurn {
    /// With no lock held: the encoder's newest texture as a picture, when it is newer than any
    /// CPU picture the capture holds, then the encoder destroyed if it was let go of.
    fn finish(self) -> Option<Picture> {
        let picture = self
            .is_fresh
            .then(|| self.encoder.copy_newest())
            .flatten()
            .and_then(|newest| picture_of(newest.width, newest.height, &newest.bgra));
        if self.is_released {
            close_encoder(Some(self.encoder));
        }
        picture
    }
}

impl Screen {
    fn start(claim: ScreenClaim) -> Result<Self, DesktopError> {
        let capture = Capture::start(JPEG_FRAMES_PER_SECOND)?;
        let feed = capture.direct_feed();
        // Capture keeps the display it opened, and makes its duplication again after a mode
        // change, the lock screen or the secure desktop, rather than end the guest's session.
        feed.hold_output();
        // Draw the host pointer into DXGI video frames by default until a viewer opts into local
        // OS cursor mode (`set_cursor_visible(false)`).
        feed.set_draw_pointer(true);
        Ok(Self {
            capture,
            feed,
            input: None,
            said_input: false,
            video: None,
            _claim: claim,
        })
    }

    /// Keeps the session's video, detached until the session turns to video.
    fn keep(&mut self, video: &GuestVideo) {
        self.video = Some(ScreenVideo {
            handle: video.handle(),
            attached_at: None,
            dropped: None,
        });
    }

    /// The session sends video from `video`, which must be this screen's. As it turns from JPEG
    /// the capture is attached to the encoder, which every new duplication frame then reaches on
    /// the GPU, and copies no CPU picture; gives the encoder's count of textures then.
    fn turn_to_video(&mut self, video: &VideoHandle) -> Result<Option<u64>, VideoFault> {
        let held = self
            .video
            .as_mut()
            .filter(|held| held.handle.is(video))
            .ok_or(VideoFault::Failed)?;
        if held.attached_at.is_some() {
            return Ok(None);
        }
        let encoder = held.handle.encoder().ok_or(VideoFault::Failed)?;
        let count = encoder.submitted();
        held.attached_at = Some(count);
        self.feed.set_pixels_wanted(false);
        self.feed.attach_encoder(Some(encoder));
        Ok(Some(count))
    }

    /// The session sends JPEG again, by its guest's choice or because its video failed: the
    /// capture is detached from the encoder and copies CPU pictures again, and the encoder pauses
    /// (or, dropped, is handed over to be destroyed). The CPU picture the capture holds is from
    /// before the turn to video, so the encoder's newest texture is the screen when the capture
    /// handed it one since it was attached.
    fn turn_to_jpeg(&mut self) -> Option<JpegTurn> {
        let held = self.video.as_mut()?;
        let attached_at = held.attached_at.take()?;
        self.feed.attach_encoder(None);
        self.feed.set_pixels_wanted(true);
        let (encoder, is_released) = match held.dropped.take() {
            Some(encoder) => {
                self.video = None;
                (encoder, true)
            }
            None => {
                held.handle.pause();
                (held.handle.encoder()?, false)
            }
        };
        Some(JpegTurn {
            is_fresh: encoder.submitted() > attached_at,
            encoder,
            is_released,
        })
    }

    /// The session dropped its source `video`: its encoder is let go of and detached from the
    /// capture. Gives it to be destroyed with no lock held, unless the session sent video, when
    /// it is kept for the JPEG path to read the screen back from.
    fn drop_video(&mut self, video: &VideoHandle) -> Option<Arc<DirectEncoder>> {
        let held = self.video.as_mut().filter(|held| held.handle.is(video))?;
        let encoder = held.handle.release()?;
        self.feed.attach_encoder(None);
        if held.attached_at.is_some() {
            held.dropped = Some(encoder);
            return None;
        }
        self.video = None;
        Some(encoder)
    }

    /// The newest frame since the last, without waiting.
    fn frame(&mut self) -> Result<Option<BgraFrame>, DesktopFault> {
        self.capture
            .next(Duration::ZERO)
            .map_err(|_| DesktopFault::Failed)
    }

    /// Applies one pointer of a guest's tag 2, in pixels of a picture of `size`, to the display
    /// capture shows: the primary button is held while it is down, and no other.
    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopError> {
        let buttons = if pointer.down {
            BTreeSet::from([Button::Primary])
        } else {
            BTreeSet::new()
        };
        self.pointer(pointer.x, pointer.y, &buttons, size)
    }

    /// Applies an absolute pointer, in pixels of a picture of `size`, and the buttons held after
    /// it, to the display capture shows ([`BoundInput::pointer`]). A button already where the
    /// guest has it posts nothing.
    fn pointer(
        &mut self,
        x: u16,
        y: u16,
        buttons: &BTreeSet<Button>,
        size: (u16, u16),
    ) -> Result<(), DesktopError> {
        let point = Point {
            x: normalize(x, size.0),
            y: normalize(y, size.1),
        };
        match self.input_now() {
            Ok(input) => input.pointer(point, buttons),
            Err(error) => self.release_dropped(buttons, error),
        }
    }

    /// Applies relative movement in the guest's counts, and the buttons held after it, to the
    /// display capture shows ([`BoundInput::motion`]).
    fn motion(&mut self, dx: i32, dy: i32, buttons: &BTreeSet<Button>) -> Result<(), DesktopError> {
        match self.input_now() {
            Ok(input) => input.motion(dx, dy, buttons),
            Err(error) => self.release_dropped(buttons, error),
        }
    }

    /// Applies one key of the guest to the display capture shows. The input keeps the keys it
    /// holds, and lets them go as it lets go of the buttons. With no input bound, the up of a
    /// key the last input holds is handed to it ([`BoundInput::let_go_key`]), as a button let
    /// go of is ([`Self::release_dropped`]), and anything else is dropped; either way `error`
    /// is given, which the caller says once.
    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopError> {
        let error = match self.input_now() {
            Ok(input) => return input.apply(Action::Key { key, transition }),
            Err(error) => error,
        };
        if transition == KeyTransition::Up {
            if let Some((_, input)) = self.input.as_mut() {
                // Its own outcome is the held set, which the next input takes over.
                let _ = input.let_go_key(key);
            }
        }
        Err(error)
    }

    /// Applies one wheel step, in the wire's pixels, where the pointer is
    /// ([`BoundInput::wheel_at_cursor`]). With no input bound, it is dropped.
    fn wheel(&mut self, horizontal: i16, vertical: i16) -> Result<(), DesktopError> {
        self.input_now()?.wheel_at_cursor(horizontal, vertical)
    }

    /// While capture is making its duplication again no input is bound to it, and a button the
    /// guest let go of is handed to the input bound to the last one
    /// ([`BoundInput::let_go_dropped`]). That reaches Windows only while the desktop still
    /// matches that input's identity (a duplication lost with the desktop unchanged); after a
    /// mode change, at the lock screen or under a UAC prompt Windows' call refuses it, and the
    /// button stays in that input's held set. The input of the next duplication takes it over
    /// ([`Self::input_now`]) and lets go of it as it is bound ([`BoundInput::succeed`]), as it
    /// does of a key the guest let go of meanwhile, and the session's end lets go of whatever
    /// is still held and says once if it could not (`guest_input release=uncertain`). Gives
    /// `error`, which the caller says once.
    fn release_dropped(
        &mut self,
        buttons: &BTreeSet<Button>,
        error: DesktopError,
    ) -> Result<(), DesktopError> {
        if let Some((_, input)) = self.input.as_mut() {
            // Its own outcome is the held set, which the later let-go reads.
            let _ = input.let_go_dropped(buttons);
        }
        Err(error)
    }

    /// The input bound to the duplication capture has now. Input bound to an earlier one lets
    /// go of what it holds first, as a Mac's does when its display changes, and the new one
    /// takes over whatever it could not let go of ([`BoundInput::succeed`]): after a mode change
    /// Windows refuses the earlier identity's ups, and the new identity's go. While no input
    /// can be bound to the new duplication the earlier one stays, holding what it could not let
    /// go of, so that a let-go still reaches it ([`Self::release_dropped`]).
    fn input_now(&mut self) -> Result<&mut BoundInput, DesktopError> {
        let bound = self.feed.binding().ok_or(DesktopError::Invalidated)?;
        if self
            .input
            .as_ref()
            .is_none_or(|(serial, _)| *serial != bound.serial)
        {
            let next = match self.input.as_mut() {
                Some((_, earlier)) => BoundInput::succeed(earlier, bound.binding)?,
                None => BoundInput::new(bound.binding)?,
            };
            self.input = Some((bound.serial, next));
        }
        Ok(&mut self.input.as_mut().expect("bound above").1)
    }

    /// Lets go of every key and button the guest's input holds, at the session's end. Said at
    /// most once, since a screen ends once, and apart from [`Self::say_input`], whose one line
    /// an input that could not be applied may have used up: one may still be down in Windows.
    /// The line says neither which nor where.
    fn let_go_input(&mut self) {
        if let Some((_, mut input)) = self.input.take() {
            if input.release().is_err() {
                eprintln!("guest_input release=uncertain");
            }
        }
    }

    /// Says once a session that its guest's input was not applied. Such a pointer is dropped:
    /// it does not end the session, as on a Mac.
    fn say_input(&mut self, error: DesktopError) {
        if !std::mem::replace(&mut self.said_input, true) {
            eprintln!("guest_input fault={error:?}");
        }
    }

    /// Lets go of the guest's input (its buttons and keys) and video, then stops its capture.
    /// Gives the encoder, taken out so that nothing starts it again, to be destroyed with no lock
    /// held. A frame wake the capture worker read before it was taken back may still come after
    /// this; it wakes a session that has ended, which does nothing.
    fn end(mut self) -> Option<Arc<DirectEncoder>> {
        self.let_go_input();
        let encoder = self
            .video
            .take()
            .and_then(|held| held.dropped.or_else(|| held.handle.release()));
        self.feed.set_draw_pointer(true);
        self.feed.attach_encoder(None);
        self.feed.on_frame(None);
        if self.capture.stop().is_err() {
            eprintln!("guest_capture stop=unconfirmed");
        }
        encoder
    }
}

/// The buttons of a guest's set, as the input layer names them.
fn buttons_of(buttons: Buttons) -> BTreeSet<Button> {
    [
        (Buttons::PRIMARY, Button::Primary),
        (Buttons::SECONDARY, Button::Secondary),
        (Buttons::MIDDLE, Button::Middle),
    ]
    .into_iter()
    .filter(|(bit, _)| buttons.contains(*bit))
    .map(|(_, button)| button)
    .collect()
}

/// Samples the Windows system cursor (`rdx_win_desktop::cursor`) with a zero-bitmap CSS keyword
/// fast path for standard Win32 shared `HCURSOR` handles, falling back to PNG rendering for custom
/// app cursors. Runs exclusively on `rdx-guest-desktop` without holding `Shared::screen`.
struct WindowsCursor {
    sender: CursorSender,
    standards: Vec<(u64, CursorKeyword)>,
    last_handle: Option<u64>,
    last_visible: Option<bool>,
}

impl WindowsCursor {
    fn new(sender: CursorSender) -> Self {
        let standard_ids = [
            (IDC_ARROW, CursorKeyword::Default),
            (IDC_IBEAM, CursorKeyword::Text),
            (IDC_HAND, CursorKeyword::Pointer),
            (IDC_CROSS, CursorKeyword::Crosshair),
            (IDC_SIZEWE, CursorKeyword::EwResize),
            (IDC_SIZENS, CursorKeyword::NsResize),
            (IDC_SIZENESW, CursorKeyword::NeswResize),
            (IDC_SIZENWSE, CursorKeyword::NwseResize),
            (IDC_SIZEALL, CursorKeyword::Move),
            (IDC_WAIT, CursorKeyword::Wait),
            (IDC_APPSTARTING, CursorKeyword::Progress),
            (IDC_NO, CursorKeyword::NotAllowed),
        ];
        let mut standards = Vec::with_capacity(standard_ids.len());
        for (resource, keyword) in standard_ids {
            // SAFETY: null instance with a predefined `IDC_*` resource loads a shared system cursor.
            let handle = unsafe { LoadCursorW(std::ptr::null_mut(), resource) } as usize as u64;
            if handle != 0 {
                standards.push((handle, keyword));
            }
        }
        Self {
            sender,
            standards,
            last_handle: None,
            last_visible: None,
        }
    }

    fn reset(&mut self) {
        self.last_handle = None;
        self.last_visible = None;
    }

    fn sample(&mut self) {
        if !self.sender.is_local() {
            return;
        }
        let Some(pointer) = rdx_win_desktop::cursor::pointer() else {
            return;
        };
        if !pointer.visible {
            if self.last_visible != Some(false) {
                self.last_visible = Some(false);
                self.last_handle = None;
                self.sender.send(CursorSample::Hidden);
            }
            return;
        }
        if self.last_visible == Some(true) && self.last_handle == Some(pointer.handle) {
            return;
        }
        self.last_visible = Some(true);
        self.last_handle = Some(pointer.handle);
        if let Some(&(_, keyword)) = self
            .standards
            .iter()
            .find(|&&(handle, _)| handle == pointer.handle)
        {
            self.sender.send(CursorSample::Keyword(keyword));
            return;
        }
        if let Some(bitmap) = rdx_win_desktop::cursor::shape(pointer.handle) {
            let hash = bitmap.fingerprint();
            if let Some(image) = bitmap.image() {
                self.sender.send(CursorSample::Image {
                    hash,
                    width: image.width,
                    height: image.height,
                    hotspot_x: image.hotspot_x,
                    hotspot_y: image.hotspot_y,
                    scale: image.scale,
                    png: image.png,
                });
                return;
            }
        }
        self.sender
            .send(CursorSample::Keyword(CursorKeyword::Default));
    }
}

/// The primary display as the guest-link service sees it, on its desktop thread.
struct WindowsDesktop {
    shared: Arc<Shared>,
    cursor: Option<WindowsCursor>,
}

impl SharedDesktop for WindowsDesktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        self.cursor = None;
        if self.shared.owner.load(Ordering::Acquire) {
            // No end follows a refused begin: its sound is stopped here.
            self.shared.stop_sound();
            return Err(DesktopFault::OwnerSession);
        }
        // Marked before the screen is waited for, so that the host's loop stops a preflight
        // that holds it and starts none in its place.
        self.shared.holding.store(true, Ordering::Release);
        let began = self.shared.begin();
        if began.is_err() {
            self.shared.holding.store(false, Ordering::Release);
            self.shared.stop_sound();
        }
        began
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        let (frame, turn) = {
            let mut screen = self.shared.screen();
            let screen = self.shared.serving(&mut screen)?;
            (screen.frame(), screen.turn_to_jpeg())
        };
        // Read back, converted and the encoder destroyed with no lock held, so that an owner's
        // admission does not wait for them. A CPU picture the capture copied before the session
        // turned to video is older than the encoder's newest texture.
        let read_back = turn.and_then(JpegTurn::finish);
        let frame = frame?;
        if read_back.is_some() {
            return Ok(read_back);
        }
        Ok(frame.as_ref().and_then(|frame| {
            picture_of(frame.geometry.width, frame.geometry.height, &frame.pixels)
        }))
    }

    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let mut screen = self.shared.screen();
        let screen = self.shared.serving(&mut screen)?;
        if let Err(error) = screen.point(pointer, size) {
            screen.say_input(error);
        }
        Ok(())
    }

    fn applies_pointer(&self) -> bool {
        true
    }

    fn pointer(&mut self, pointer: ButtonPointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let mut screen = self.shared.screen();
        let screen = self.shared.serving(&mut screen)?;
        let buttons = buttons_of(pointer.buttons);
        if let Err(error) = screen.pointer(pointer.x, pointer.y, &buttons, size) {
            screen.say_input(error);
        }
        Ok(())
    }

    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        let mut screen = self.shared.screen();
        let screen = self.shared.serving(&mut screen)?;
        let buttons = buttons_of(motion.buttons());
        if let Err(error) = screen.motion(motion.dx().into(), motion.dy().into(), &buttons) {
            screen.say_input(error);
        }
        Ok(())
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        let mut screen = self.shared.screen();
        let screen = self.shared.serving(&mut screen)?;
        if let Err(error) = screen.wheel(wheel.dx(), wheel.dy()) {
            screen.say_input(error);
        }
        Ok(())
    }

    fn applies_keys(&self) -> bool {
        true
    }

    /// A key is applied as a pointer is: one that cannot be applied is said once and dropped,
    /// and never ends the session.
    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
        let mut screen = self.shared.screen();
        let screen = self.shared.serving(&mut screen)?;
        if let Err(error) = screen.key(key, transition) {
            screen.say_input(error);
        }
        Ok(())
    }

    fn end(&mut self) {
        self.cursor = None;
        self.shared.end_screen();
        // Nothing of the guest's sound reaches the session after its end.
        self.shared.stop_sound();
        self.shared.holding.store(false, Ordering::Release);
    }

    fn mic(&mut self) -> Option<rdx_guest_link::MicFeed> {
        None
    }

    fn cursor(&mut self) -> Option<CursorFeed> {
        let (sender, feed) = cursor_feed();
        self.cursor = Some(WindowsCursor::new(sender));
        Some(feed)
    }

    fn set_cursor_visible(&mut self, visible: bool) {
        {
            let mut screen = self.shared.screen();
            if let Ok(screen) = self.shared.serving(&mut screen) {
                screen.feed.set_draw_pointer(visible);
            }
        }
        if !visible {
            if let Some(cursor) = self.cursor.as_mut() {
                cursor.reset();
            }
        }
    }

    fn cursor_tick(&mut self) {
        if let Some(cursor) = self.cursor.as_mut() {
            cursor.sample();
        }
    }

    /// The computer's sound from process loopback, for a guest whose link carries it
    /// ([`super::sound`]). A computer whose capture does not open gives no feed, so its guest is
    /// not offered sound and its asker is told this computer shares none; none is made while an
    /// owner's session holds the host.
    #[cfg(feature = "direct-audio")]
    fn sound(&mut self) -> Option<SoundFeed> {
        // A sound a session's end did not let go is stopped first.
        self.shared.stop_sound();
        if self.shared.owner.load(Ordering::Acquire) {
            return None;
        }
        let (sound, feed) = super::sound::start()?;
        self.shared.keep_sound(sound).then_some(feed)
    }

    /// The Direct host's encoder (`direct_media::encoder_backend`: the primary adapter's hardware
    /// transforms, else Microsoft's software H.264 transform), attached to the guest's capture
    /// while the session sends video. A computer with neither, or whose encoder cannot be made,
    /// serves its guests JPEG.
    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        let backend = crate::direct_media::encoder_backend()?;
        // Made with no lock held, so that an owner's admission does not wait for it; dropped
        // after the lock is let go when the screen no longer serves.
        let Some(video) = GuestVideo::new(backend) else {
            eprintln!("guest_video encoder=unavailable");
            return None;
        };
        let feed = {
            let mut screen = self.shared.screen();
            let screen = self.shared.serving(&mut screen).ok()?;
            screen.keep(&video);
            screen.feed.clone()
        };
        Some(Box::new(WindowsVideo {
            shared: Arc::clone(&self.shared),
            handle: video.handle(),
            feed,
            video,
        }))
    }

    fn watch(&mut self, wake: FrameWake) {
        let mut screen = self.shared.screen();
        if let Ok(screen) = self.shared.serving(&mut screen) {
            screen.feed.on_frame(Some(Arc::new(move || wake.frame())));
        }
    }

    fn summary(&mut self, summary: &SessionSummary) {
        let line = summary.to_string();
        eprintln!("{line}");
        append_guest_session_log(&line);
    }

    fn thread_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        Some(Arc::new(crate::direct_media::prefer_interactive_scheduling))
    }
}

/// A guest's video on the desktop thread: the screen's encoder, while the screen serves the
/// guest. A screen that no longer does (taken for an owner's session, its capture failed, or let
/// go) fails it, and the JPEG picture the session then asks for says why.
struct WindowsVideo {
    shared: Arc<Shared>,
    handle: VideoHandle,
    feed: DirectFeed,
    video: GuestVideo,
}

impl VideoSource for WindowsVideo {
    fn codecs(&self) -> u8 {
        self.video.codecs()
    }

    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let attached = {
            let mut screen = self.shared.screen();
            let screen = self
                .shared
                .serving(&mut screen)
                .map_err(|_| VideoFault::Failed)?;
            screen.turn_to_video(&self.handle)?
        };
        if let Some(count) = attached {
            self.video.attached(count);
        }
        self.video.latch()
    }

    fn captured_at(&self) -> Option<Instant> {
        self.video.captured_at()
    }

    /// Encoded with no lock held, so that an owner's admission does not wait for the frame: it
    /// lets go of the video meanwhile, which ends the wait as failed and starts nothing again.
    fn submit(&mut self, size: (u16, u16), codec: VideoCodec, key: bool) -> Result<(), VideoFault> {
        {
            let mut screen = self.shared.screen();
            self.shared
                .serving(&mut screen)
                .map_err(|_| VideoFault::Failed)?;
        }
        self.video.submit(size, codec, key)
    }

    fn poll(&mut self) -> rdx_guest_link::VideoPoll {
        if self.feed.has_ended() {
            self.video.fail();
            return rdx_guest_link::VideoPoll::Failed;
        }
        self.video.poll()
    }

    fn watch_output(&mut self, wake: FrameWake) {
        self.video.watch_output(wake);
    }

    fn set_rate(&mut self, rate: VideoRate) {
        self.video.set_rate(rate, self.feed.sampling_fps());
    }
}

impl Drop for WindowsVideo {
    /// A screen that ended let go of the video already. The encoder is destroyed once the lock
    /// is let go.
    fn drop(&mut self) {
        let encoder = self
            .shared
            .screen()
            .as_mut()
            .and_then(|screen| screen.drop_video(&self.handle));
        close_encoder(encoder);
    }
}

/// Resolves the Windows host's `logs` directory for detached guest session summaries.
///
/// An elevated host (or one whose privilege state cannot be read) writes only to the
/// administrator-only `logs` directory under `Program Files` so a standard account process cannot
/// redirect writes through a junction. A non-elevated host honors `RDX_STATE_DIR` when set and
/// otherwise writes to `logs` beside the installed channel's LAN store.
fn guest_session_log_dir() -> Option<PathBuf> {
    match rdx_control::current_process_elevated() {
        Ok(false) => {
            if let Some(state_dir) = std::env::var_os("RDX_STATE_DIR") {
                if !state_dir.is_empty() {
                    return Some(PathBuf::from(state_dir).join("logs"));
                }
            }
            let store = rdx_control::installed_lan_root().ok()?;
            Some(store.parent()?.join("logs"))
        }
        _ => rdx_control::windows_package::elevated_log_root().ok(),
    }
}

/// Formats `time` as an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
fn format_utc_timestamp(time: SystemTime) -> String {
    let dur = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (secs / 86_400) as i64;
    let sec_of_day = secs % 86_400;
    let hour = sec_of_day / 3_600;
    let minute = (sec_of_day % 3_600) / 60;
    let second = sec_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Best-effort append of one UTC-timestamped guest session summary line to `guest-sessions.log`.
fn append_guest_session_log(summary: &str) {
    let Some(directory) = guest_session_log_dir() else {
        return;
    };
    let _ = append_guest_session_log_to(
        &directory,
        SystemTime::now(),
        summary,
        GUEST_SESSION_LOG_ROTATE_BYTES,
    );
}

fn append_guest_session_log_to(
    directory: &Path,
    now: SystemTime,
    summary: &str,
    rotate_bytes: u64,
) -> io::Result<()> {
    match fs::create_dir(directory) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let sanitized = summary.replace(['\r', '\n'], " ");
    let line = format!("{} {sanitized}\n", format_utc_timestamp(now));
    let path = directory.join(GUEST_SESSION_LOG_FILE);
    let existing = fs::metadata(&path).map_or(0, |meta| meta.len());
    if existing > 0 && existing.saturating_add(line.len() as u64) > rotate_bytes {
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        let _ = fs::rename(&path, PathBuf::from(rotated));
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(line.as_bytes())
}

/// Why a link is refused for what it grants: a host that runs elevated, or cannot tell that it
/// does not, opens none with input, which carries the guest's keys as well as its pointer. The
/// owner lets input reach windows that run as administrator only for an administrator's account
/// connecting, and a link's guest is no account this host can name, so that fails closed for
/// it. An elevated process's SendInput reaches every window, so the host cannot let such a
/// link's input reach only the ordinary ones.
fn input_refusal(grants_input: bool, elevated: io::Result<bool>) -> Option<GuestOpenRefusal> {
    (grants_input && elevated.unwrap_or(true)).then_some(GuestOpenRefusal::ElevatedInput)
}

/// BGRA rows of `width` x `height`, a frame or the encoder's newest texture, as the guest-link
/// service takes a picture: RGBA, every pixel opaque. None for sides a picture cannot hold or
/// pixels that do not fill them.
fn picture_of(width: u32, height: u32, bgra: &[u8]) -> Option<Picture> {
    let width = u16::try_from(width).ok()?;
    let height = u16::try_from(height).ok()?;
    if bgra.len() != usize::from(width) * usize::from(height) * 4 {
        return None;
    }
    let mut rgba = Vec::with_capacity(bgra.len());
    for pixel in bgra.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xff]);
    }
    Some(Picture {
        width,
        height,
        rgba,
    })
}

/// From a pixel of a picture `span` pixels across to the input's 0..=65535, the last pixel
/// reaching the far edge.
fn normalize(pixel: u16, span: u16) -> u16 {
    if span <= 1 {
        return 0;
    }
    let last = u32::from(span - 1);
    let point = u32::from(pixel).min(last) * 65535;
    u16::try_from(point.div_ceil(last)).unwrap_or(u16::MAX)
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

/// What the guest-link host last said it holds, and whether the host's status has taken it.
#[derive(Default)]
struct Said {
    links: Option<Held>,
    is_new: bool,
}

/// This host's guest links: the guest-link host that mints and serves them, and the screen it
/// shares.
pub(crate) struct GuestLinks {
    /// Polls `guest-direct-p2p.json` and drives `host.set_direct_p2p`. Dropped before `host`.
    p2p_setting: Option<crate::guest_p2p_setting::GuestP2pRunner>,
    /// Keeps Web Connect going on `host` (`crate::web_connect`). Dropped before `host`.
    web: Option<rdx_guest_link::web_runner::WebRunner>,
    /// Whether a browser's Web Connect session is open now.
    web_session: Arc<AtomicBool>,
    host: Option<GuestHost>,
    shared: Arc<Shared>,
    said: Arc<Mutex<Said>>,
}

impl GuestLinks {
    /// Starts serving guest links on `control`'s pipe.
    pub(crate) fn start(control: &WindowsHostControl) -> Self {
        let shared = Arc::new(Shared {
            owner: AtomicBool::new(false),
            screen: Mutex::new(None),
            holding: AtomicBool::new(false),
            sound: Mutex::new(None),
        });
        let said = Arc::new(Mutex::new(Said::default()));
        let heard = Arc::clone(&said);
        let on_state: OnState = Box::new(move |links| {
            let mut said = heard.lock().unwrap_or_else(PoisonError::into_inner);
            *said = Said {
                links,
                is_new: true,
            };
        });
        let desktop_shared = Arc::clone(&shared);
        let start: Start = Box::new(move || {
            let plan_key = rdx_guest_link::built_in_key().map_err(GuestOpenRefusal::from)?;
            let owner = Arc::clone(&desktop_shared);
            let config = ServiceConfig {
                plan_key,
                clock: rdx_guest_link::system_clock(),
                owner_session: Arc::new(move || owner.owner.load(Ordering::Acquire)),
                // Only a link minted for billing sends it, to billing's list of links.
                host_name: listed_name(),
            };
            let desktop: Box<dyn SharedDesktop> = Box::new(WindowsDesktop {
                shared: Arc::clone(&desktop_shared),
                cursor: None,
            });
            Ok((config, desktop))
        });
        let host = match GuestHost::start(start, on_state) {
            Ok(host) => {
                host.set_web_mic(false);
                let deliver = host.deliverer();
                control.serve_guest_links(move |request| {
                    let elevated = rdx_control::current_process_elevated();
                    match input_refusal(request.input, elevated) {
                        Some(refusal) => {
                            let _ = request.refuse(refusal);
                        }
                        None => deliver(request),
                    }
                });
                Some(host)
            }
            Err(_) => {
                eprintln!("guest_links start=failed");
                control.serve_guest_links(|request| {
                    let _ = request.refuse(GuestOpenRefusal::HostStartFailed);
                });
                None
            }
        };
        let web_session = Arc::new(AtomicBool::new(false));
        let web = host.as_ref().and_then(|host| {
            let serve = host.web_server();
            let shown = Arc::clone(&web_session);
            // An elevated host serves Web Connect with input: a grant names the RDX account this
            // computer's Windows account is signed in to, the one account Web Connect admits. Any
            // program of this Windows account can change that sign-in, as it can the LAN pairings
            // an elevated host also lets in (docs/cli.md, "What it does not protect against").
            crate::web_connect::start(
                control.instance().clone(),
                Box::new(serve),
                Box::new(|| Some(listed_name()).filter(|name| !name.is_empty())),
                Box::new(move |presence| shown.store(presence.session, Ordering::Release)),
            )
        });
        if host.is_some() && web.is_none() {
            eprintln!("web_connect start=failed");
        }
        let p2p_setting = host.as_ref().and_then(|host| {
            crate::guest_p2p_setting::GuestP2pRunner::start(
                control.instance().clone(),
                Box::new(host.direct_p2p_setter()),
            )
        });
        if host.is_some() && p2p_setting.is_none() {
            eprintln!("guest_p2p_setting start=failed");
        }
        Self {
            p2p_setting,
            web,
            web_session,
            host,
            shared,
            said,
        }
    }

    /// Whether a browser's Web Connect session is open now.
    pub(crate) fn web_session(&self) -> bool {
        self.web_session.load(Ordering::Acquire)
    }

    /// Whether a Web Connect or Guest Link remote microphone is actively live.
    pub(crate) fn mic_active(&self) -> bool {
        false
    }

    fn said(&self) -> MutexGuard<'_, Said> {
        self.said.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the host holds of guest links now, for its status.
    pub(crate) fn status(&self) -> Option<Held> {
        self.said().links
    }

    /// Whether that changed since this was last asked.
    pub(crate) fn take_change(&self) -> bool {
        std::mem::take(&mut self.said().is_new)
    }

    /// Whether a guest's session holds the screen, or is about to, so that no preflight may
    /// capture it.
    pub(crate) fn holds_screen(&self) -> bool {
        self.shared.holding.load(Ordering::Acquire)
    }

    /// The desktop the guest's capture is bound to now, as a preflight would find it. None
    /// while it has no binding, and while the desktop thread holds the screen, which is not
    /// waited for.
    pub(crate) fn screen_identity(&self) -> Option<PublicDesktopIdentity> {
        let screen = self.shared.screen.try_lock().ok()?;
        let bound = screen.as_ref()?.feed.binding()?;
        bound.binding.public_desktop_identity().ok()
    }

    /// An owner's session is being admitted, which comes before a guest: no guest is let in
    /// from now until [`Self::owner_left`], and the guest's input and capture are let go before
    /// this returns, or past [`LET_GO_WAIT`].
    pub(crate) async fn owner_admitting(&self) {
        self.shared.owner.store(true, Ordering::Release);
        self.let_go("owner_session").await;
    }

    /// Lets go of the guest's input and capture away from the host's loop, which waits for
    /// that for [`LET_GO_WAIT`] at most. `why` names the end in the host's output.
    async fn let_go(&self, why: &str) {
        let shared = Arc::clone(&self.shared);
        let letting_go = tokio::task::spawn_blocking(move || shared.let_go());
        match tokio::time::timeout(LET_GO_WAIT, letting_go).await {
            Ok(Ok(true)) => eprintln!("guest_capture ended={why}"),
            Ok(Ok(false)) => {}
            Ok(Err(_)) | Err(_) => eprintln!("guest_capture stop=unconfirmed"),
        }
    }

    /// The owner's session has ended, or was not admitted.
    pub(crate) fn owner_left(&self) {
        self.shared.owner.store(false, Ordering::Release);
    }

    /// The host stops: every link is turned off, and the guest-link host is waited for, for
    /// [`STOP_WAIT`] at most. The guest's session ends as the host's stop, and its input and
    /// capture are let go; any its desktop thread has not let go of by then are let go here.
    pub(crate) async fn stop(&mut self) {
        // The setting runner and Web Connect stop before the guest-link host goes.
        if let Some(p2p_setting) = self.p2p_setting.take() {
            p2p_setting.stop();
        }
        if let Some(web) = self.web.take() {
            web.stop();
        }
        let Some(host) = self.host.take() else {
            return;
        };
        host.stop();
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        while !host.is_finished() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(STOP_POLL).await;
        }
        if !host.is_finished() {
            eprintln!("guest_links stop=unconfirmed");
        }
        self.let_go("host_stopped").await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DXGI gives BGRA with an alpha that means nothing; a guest is sent RGBA, opaque. A frame
    /// whose pixels do not fill its sides is not sent at all.
    #[test]
    fn a_frame_is_sent_as_opaque_rgba_and_one_out_of_shape_is_not() {
        let picture = picture_of(2, 1, &[1, 2, 3, 0, 4, 5, 6, 0]).expect("a picture");
        assert_eq!((picture.width, picture.height), (2, 1));
        assert_eq!(picture.rgba, [3, 2, 1, 0xff, 6, 5, 4, 0xff]);
        assert!(picture_of(2, 2, &[0; 8]).is_none());
    }

    /// A guest's button bits name the buttons they say: bit 1 is the secondary and bit 2 the
    /// middle, not the DOM's button numbers.
    #[test]
    fn a_guests_button_bits_map_to_their_own_buttons() {
        let held = |bits| buttons_of(Buttons::new(bits).unwrap());
        assert_eq!(held(0), BTreeSet::new());
        assert_eq!(held(0b001), BTreeSet::from([Button::Primary]));
        assert_eq!(held(0b010), BTreeSet::from([Button::Secondary]));
        assert_eq!(held(0b100), BTreeSet::from([Button::Middle]));
        assert_eq!(
            held(0b111),
            BTreeSet::from([Button::Primary, Button::Secondary, Button::Middle])
        );
    }

    /// A link with input, which takes the guest's keys and pointer, is refused by a host that
    /// runs elevated, and by one that cannot read whether it does; a view-only link is not.
    #[test]
    fn an_elevated_host_opens_no_link_that_takes_the_keys_or_the_pointer() {
        let unreadable = || Err(io::Error::other("token unreadable"));
        let refused = Some(GuestOpenRefusal::ElevatedInput);
        assert_eq!(input_refusal(true, Ok(true)), refused);
        assert_eq!(input_refusal(true, unreadable()), refused);
        assert_eq!(input_refusal(true, Ok(false)), None);
        assert_eq!(input_refusal(false, Ok(true)), None);
        assert_eq!(input_refusal(false, unreadable()), None);
    }

    /// Wherever a guest's session lets go of its sound (an owner's admission, the session's end,
    /// a begin refused for an owner's session, or a sound made while an owner's session was
    /// admitted), its capture is stopped, and with no lock of the screen or the sound held, so
    /// that an owner's admission never waits on a lock for it.
    #[cfg(feature = "direct-audio")]
    #[test]
    fn a_guests_sound_stops_with_no_lock_held_wherever_its_session_lets_go() {
        use std::sync::{mpsc, Weak};

        /// Stands in for the sound's capture: says, as it is stopped, whether either lock was
        /// held then. One still kept as the host's links go says nothing.
        struct Capture {
            shared: Weak<Shared>,
            stopped: mpsc::Sender<(bool, bool)>,
        }

        impl Drop for Capture {
            fn drop(&mut self) {
                let Some(shared) = self.shared.upgrade() else {
                    return;
                };
                let held = (
                    shared.screen.try_lock().is_err(),
                    shared.sound.try_lock().is_err(),
                );
                let _ = self.stopped.send(held);
            }
        }

        type LetGo = fn(&Arc<Shared>, GuestSound);
        let paths: [(&str, LetGo); 4] = [
            ("an owner's admission", |shared, sound| {
                assert!(shared.keep_sound(sound));
                shared.owner.store(true, Ordering::Release);
                shared.let_go();
            }),
            ("the session's end", |shared, sound| {
                assert!(shared.keep_sound(sound));
                WindowsDesktop {
                    shared: Arc::clone(shared),
                    cursor: None,
                }
                .end();
            }),
            ("a begin refused for an owner's session", |shared, sound| {
                assert!(shared.keep_sound(sound));
                shared.owner.store(true, Ordering::Release);
                let mut desktop = WindowsDesktop {
                    shared: Arc::clone(shared),
                    cursor: None,
                };
                assert_eq!(desktop.begin(), Err(DesktopFault::OwnerSession));
            }),
            (
                "a sound made while an owner's session was admitted",
                |shared, sound| {
                    shared.owner.store(true, Ordering::Release);
                    assert!(!shared.keep_sound(sound));
                },
            ),
        ];
        for (path, let_go) in paths {
            let shared = Arc::new(Shared {
                owner: AtomicBool::new(false),
                screen: Mutex::new(None),
                holding: AtomicBool::new(false),
                sound: Mutex::new(None),
            });
            let (stopped, heard) = mpsc::channel();
            let (mut sound, _feed) = GuestSound::start().expect("a lane");
            sound.keep_capture(Capture {
                shared: Arc::downgrade(&shared),
                stopped,
            });
            let_go(&shared, sound);
            assert_eq!(heard.try_recv(), Ok((false, false)), "{path}");
            assert!(!shared.stop_sound(), "{path}");
        }
    }

    /// The picture's first pixel reaches the display's near edge and its last the far one,
    /// whatever size the guest was sent; a pixel past the picture stays on the display.
    #[test]
    fn a_guests_pointer_spans_the_whole_display() {
        assert_eq!(normalize(0, 1280), 0);
        assert_eq!(normalize(1279, 1280), u16::MAX);
        assert_eq!(normalize(5000, 1280), u16::MAX);
        assert_eq!(normalize(7, 1), 0);
    }

    /// Detached Windows host guest-session summaries append UTC-timestamped lines to
    /// `guest-sessions.log` and rotate to `guest-sessions.log.1` once the size bound is reached.
    #[test]
    fn guest_session_log_appends_utc_lines_and_rotates() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T23:59:59.123Z (leap day)
        let leap = UNIX_EPOCH + Duration::from_millis((19_782 * 86_400 + 86_399) * 1_000 + 123);
        assert_eq!(format_utc_timestamp(leap), "2024-02-29T23:59:59.123Z");

        let base =
            std::env::temp_dir().join(format!("rdx-guest-session-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let logs = base.join("logs");

        append_guest_session_log_to(&logs, UNIX_EPOCH, "guest_session seconds=1.0", 96).unwrap();
        append_guest_session_log_to(&logs, leap, "guest_session seconds=2.0\nextra", 96).unwrap();
        let active = fs::read_to_string(logs.join(GUEST_SESSION_LOG_FILE)).unwrap();
        let rotated = fs::read_to_string(logs.join("guest-sessions.log.1")).unwrap();
        assert_eq!(
            rotated,
            "1970-01-01T00:00:00.000Z guest_session seconds=1.0\n"
        );
        assert_eq!(
            active,
            "2024-02-29T23:59:59.123Z guest_session seconds=2.0 extra\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    #[ignore = "interactive desktop probe; set RDX_GUEST_PROBE_DIR to an owned private evidence directory"]
    async fn interactive_guest_desktop_probe() {
        use ed25519_dalek::SigningKey;
        use rdx_guest_link::{sign, system_clock, Control, GuestService, MintRequest, Splice};
        use std::{net::SocketAddr, path::PathBuf, time::SystemTime};

        let directory = PathBuf::from(
            std::env::var_os("RDX_GUEST_PROBE_DIR").expect("private evidence directory"),
        );
        assert!(
            directory.is_dir(),
            "create the private evidence directory first"
        );
        let seconds = std::env::var("RDX_GUEST_PROBE_SECONDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(900)
            .clamp(30, 1800);
        rdx_win_desktop::enable_per_monitor_dpi().expect("DPI awareness");
        let splice = Splice::bind(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            Some(directory.join("page")),
        )
        .await
        .expect("local splice");
        let key = SigningKey::from_bytes(&[0x51; 32]);
        let plan = sign(
            SystemTime::now() + Duration::from_secs(seconds + 60),
            &[0x27; 16],
            &key,
        )
        .expect("local plan");
        let shared = Arc::new(Shared {
            owner: AtomicBool::new(false),
            screen: Mutex::new(None),
            holding: AtomicBool::new(false),
            sound: Mutex::new(None),
        });
        let config = ServiceConfig {
            plan_key: key.verifying_key(),
            clock: system_clock(),
            owner_session: Arc::new(|| false),
            host_name: String::new(),
        };
        let (service, _events) = GuestService::start(
            config,
            Box::new(WindowsDesktop {
                shared: Arc::clone(&shared),
                cursor: None,
            }),
        )
        .expect("guest service");
        let socket = format!("ws://{}", splice.local_addr());
        let page = format!("http://{}", splice.local_addr());
        let minted = service
            .mint(&MintRequest {
                splice: &socket,
                page: &page,
                plan: &plan,
                seconds,
                control: Control::Input,
                sound: false,
                mic: false,
                billing: None,
            })
            .expect("local link");
        std::fs::write(
            directory.join("desktop-link.local.txt"),
            minted.url.as_str(),
        )
        .expect("private link file");
        println!("interactive desktop guest ready; link saved to private evidence directory");
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline && !directory.join("stop").exists() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        drop(minted);
        tokio::task::spawn_blocking(move || service.stop())
            .await
            .expect("guest stopped");
        splice.close().await;
        assert!(shared.screen().is_none(), "capture released");
        assert!(
            !shared.holding.load(Ordering::Acquire),
            "screen ownership released"
        );
    }
}
