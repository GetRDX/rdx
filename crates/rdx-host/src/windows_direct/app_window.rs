//! A Windows host's application window (the app-stream design; docs/direct.md §21.16): the
//! platform the session's loop turns its app-window machine with, over a mailbox the input pump
//! serves, and the pump's own turn, which looks for the window the viewer named, captures and
//! follows it, gives input its place, passes on the size the viewer asks for and makes the
//! application's icon. The rules it follows are in `rdx_win_desktop::app_window`, and the list
//! of applications a peer may ask for is answered here too. The application, its name, the
//! window's title and the icon stay in memory and in the session's messages: logs carry fixed
//! words and numbers only.
//!
//! The picture is the window's own capture (`WindowCapture`, Windows.Graphics.Capture), which
//! feeds the session's encoder in place of Desktop Duplication: nothing of the desktop, of another
//! window or of another output is in it. Desktop Duplication goes on beside it for input alone,
//! whose binding is to the output that holds the window (§21.6).

use super::{Bell, PUMP_TICK};
use rdx_host::app_window::AppWindowPlatform;
use rdx_input::app_window::{EndReason, Icon, Phase, Size, State};
use rdx_session::{HostApp, PendingRequest};
use rdx_win_desktop::app_window::{
    self as rules, Aim, Aimed, AppProcess, CaptureStatus, Finding, Follower, Moved, Read, Reading,
    Rect, Seen, WindowAim, WindowCapture,
};
use rdx_win_desktop::direct_encoder::DirectEncoder;
use rdx_win_desktop::{DirectFeed, OutputKey};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How often a session looks for its window while none came: each look reads every window.
const LOOK_INTERVAL: Duration = Duration::from_millis(100);
/// The edges, in pixels, the icon is made at, the first that fits the wire going (as on a Mac).
const ICON_EDGES: [u16; 2] = [64, 32];

/// Whether this host shows one application's window (`app-window`): a host on a Windows that
/// captures a window by itself (Windows.Graphics.Capture), on every channel. One that cannot answers
/// no `app-window` rather than cut the window from the desktop.
pub(crate) fn shows_app_windows() -> bool {
    rules::can_capture_windows()
}

/// Whether this host lists the applications it can show a window of, as a macOS host does
/// (`public_host::lists_apps`): one that shows them ([`shows_app_windows`]) and serves sessions
/// without a WebRTC peer, as it did when it started (`serves`) and does now. Any other answers
/// an apps request as it answers a status one, which its peer reads as a host that lists none.
pub(crate) fn lists_apps(serves: bool) -> bool {
    serves && crate::direct_media::serves_direct_sessions() && shows_app_windows()
}

/// How many apps requests are answered at once. One more is closed unanswered, which its peer
/// reads as a host that lists none.
const MAX_APPS_ANSWERS: usize = 2;

/// The apps answers being read now, of [`MAX_APPS_ANSWERS`].
static ANSWERING: AtomicUsize = AtomicUsize::new(0);

/// One apps answer being read.
struct AppsAnswering;

impl AppsAnswering {
    fn take() -> Option<Self> {
        let before = ANSWERING.fetch_add(1, Ordering::AcqRel);
        // Dropped at once when there is no room, which gives the place back.
        let taken = Self;
        (before < MAX_APPS_ANSWERS).then_some(taken)
    }
}

impl Drop for AppsAnswering {
    fn drop(&mut self) {
        ANSWERING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Answers a peer that admission let in and that asked for the applications this host can
/// show, off the admission loop, as a macOS host does: the list is read on a blocking thread
/// and the peer gets it before the request's own deadline or nothing. It goes to that peer
/// only and is never logged.
pub(crate) fn answer_apps(request: PendingRequest) {
    let Some(answering) = AppsAnswering::take() else {
        return;
    };
    tokio::spawn(async move {
        let _answering = answering;
        let listed = tokio::task::spawn_blocking(host_apps).await;
        let (apps, has_more) = listed.unwrap_or_default();
        let _ = request.apps(apps, has_more).await;
    });
}

/// The applications this computer shows a window of now, by name, and whether it has more
/// windows than one list reads. Every one runs: a Windows host opens no application. It reads
/// each program's description from the disk: never on the admission loop.
fn host_apps() -> (Vec<HostApp>, bool) {
    let windows = rules::top_windows(true);
    let has_more = windows.len() >= rules::MAX_LISTED;
    let apps = rules::listed_apps(&windows)
        .into_iter()
        .map(|app| HostApp {
            id: app.id,
            name: app.name,
            is_running: true,
        })
        .collect();
    (apps, has_more)
}

/// What the session's loop and the pump hand each other.
#[derive(Default)]
struct Mailbox {
    /// The application the viewer named, until the pump takes it.
    app: Option<String>,
    /// The viewer reads APP_ICON.
    reads_icon: bool,
    /// The size the loop asked for, until the pump takes it.
    size: Option<Size>,
    /// A state the pump read that the loop has not taken.
    state: Option<State>,
    /// The icon its thread made, until the loop takes it.
    icon: Option<Icon>,
}

/// The window's capture and the encoder it feeds.
#[derive(Default)]
struct Captured {
    /// The encoder the session attached, which the capture feeds once it runs.
    encoder: Option<Arc<DirectEncoder>>,
    /// The window's capture, from when its window is found until its session ends.
    capture: Option<WindowCapture>,
    /// The window's size as last read, in pixels: the encoder's size until capture gives one.
    frame: Option<(u32, u32)>,
}

/// The application window of a session that settled `app-window`, shared by the loop, the pump,
/// the encoder's attach and the input worker.
pub(super) struct AppLane {
    mailbox: Mutex<Mailbox>,
    /// The capture and its encoder. Lock order: the capture's own native lock, which a picture
    /// handed to the encoder holds, is taken under this one and never the other way round, and
    /// no encoder or capture is dropped with this held.
    captured: Mutex<Captured>,
    /// Where input lands now.
    aim: Arc<WindowAim>,
    /// A frame of the window was encoded since the pump last looked.
    has_frame: AtomicBool,
    /// The icon's thread left an icon in the mailbox since the pump last looked.
    has_icon: AtomicBool,
    bell: Arc<Bell>,
}

impl AppLane {
    pub(super) fn new(bell: &Arc<Bell>) -> Self {
        Self {
            mailbox: Mutex::default(),
            captured: Mutex::default(),
            aim: Arc::default(),
            has_frame: AtomicBool::new(false),
            has_icon: AtomicBool::new(false),
            bell: Arc::clone(bell),
        }
    }

    fn mailbox(&self) -> MutexGuard<'_, Mailbox> {
        self.mailbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn captured(&self) -> MutexGuard<'_, Captured> {
        self.captured.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where the session's input worker aims.
    pub(super) fn aim(&self) -> Arc<WindowAim> {
        Arc::clone(&self.aim)
    }

    /// The window's size, which the viewer's box fits: of its newest picture, else as last
    /// read; None before its window is found.
    pub(super) fn native_size(&self) -> Option<rdx_win_desktop::capture_size::Size> {
        let captured = self.captured();
        let pictured = captured
            .capture
            .as_ref()
            .and_then(|capture| capture.status().size);
        let (width, height) = pictured.or(captured.frame)?;
        Some(rdx_win_desktop::capture_size::Size { width, height })
    }

    /// The encoder the session attached, None when it detached one: the window's capture feeds
    /// it, and Desktop Duplication never does.
    pub(super) fn attach(&self, encoder: Option<Arc<DirectEncoder>>) {
        let (replaced, released) = {
            let mut captured = self.captured();
            let replaced = std::mem::replace(&mut captured.encoder, encoder.clone());
            let released = captured
                .capture
                .as_ref()
                .and_then(|capture| capture.attach(encoder));
            (replaced, released)
        };
        drop((replaced, released));
    }

    /// The window's capture runs from here on, feeding the encoder attached.
    fn start_capture(&self, capture: WindowCapture) {
        let released = {
            let mut captured = self.captured();
            let released = capture.attach(captured.encoder.clone());
            captured.capture = Some(capture);
            released
        };
        drop(released);
    }

    /// The window's capture ends: no picture of it reaches the encoder any more.
    fn stop_capture(&self) {
        let capture = self.captured().capture.take();
        drop(capture);
    }

    /// How the capture stands; None while there is none.
    fn status(&self) -> Option<CaptureStatus> {
        self.captured().capture.as_ref().map(WindowCapture::status)
    }

    /// Whether the encoder is given no picture of the window.
    fn set_hold(&self, is_held: bool) {
        if let Some(capture) = &self.captured().capture {
            capture.set_hold(is_held);
        }
    }

    /// Whether the pointer is drawn into the window's pictures: while the viewer does not draw it.
    pub(super) fn set_draws_cursor(&self, draws: bool) {
        if let Some(capture) = &self.captured().capture {
            capture.set_draws_cursor(draws);
        }
    }

    fn note_frame(&self, frame: Rect) {
        let size = |length: i64| u32::try_from(length).ok().filter(|length| *length >= 2);
        self.captured().frame = size(frame.width()).zip(size(frame.height()));
    }

    /// The controller accepted a frame of the window.
    pub(super) fn frame_accepted(&self) {
        self.has_frame.store(true, Ordering::Release);
    }
}

impl AppWindowPlatform for AppLane {
    fn open(&self, app: &str, reads_icon: bool) {
        let mut mailbox = self.mailbox();
        mailbox.app = Some(app.to_owned());
        mailbox.reads_icon = reads_icon;
        drop(mailbox);
        self.bell.ring();
    }

    fn resize(&self, size: Size) {
        self.mailbox().size = Some(size);
        self.bell.ring();
    }

    fn take_state(&self) -> Option<State> {
        self.mailbox().state.take()
    }

    fn take_icon(&self) -> Option<Icon> {
        self.mailbox().icon.take()
    }
}

/// The window a session shows, once found.
struct Target {
    handle: u64,
    /// The thread that made it, whose popups are its own.
    thread: u32,
    /// The process of its application, for its icon.
    process: u32,
    /// That process, to tell a closed window from a quit application; None when it could not
    /// be opened, when a window gone reads as closed.
    app_process: Option<AppProcess>,
}

/// The pump's part of the application window: what it looks for and follows. Only the pump
/// touches it.
pub(super) struct AppFollow {
    lane: Arc<AppLane>,
    origin: Instant,
    /// The application the viewer named, once taken, and when.
    app: Option<(String, Instant)>,
    reads_icon: bool,
    looked_at: Option<Instant>,
    target: Option<Target>,
    follower: Follower,
    /// A size the viewer asked for that has not been applied.
    size: Option<Size>,
    /// The output Desktop Duplication was asked to show for the window's input.
    asked_output: Option<OutputKey>,
    /// When the window was last read, and how its capture stood then.
    followed_at: Option<Instant>,
    followed_status: Option<CaptureStatus>,
    /// Whether the encoder is to be given no picture, applied once it has the window's size.
    is_held: bool,
    is_icon_asked: bool,
    has_said_refused: bool,
}

impl AppFollow {
    pub(super) fn new(lane: &Arc<AppLane>) -> Self {
        Self {
            lane: Arc::clone(lane),
            origin: Instant::now(),
            app: None,
            reads_icon: false,
            looked_at: None,
            target: None,
            follower: Follower::new(),
            size: None,
            asked_output: None,
            followed_at: None,
            followed_status: None,
            is_held: true,
            is_icon_asked: false,
            has_said_refused: false,
        }
    }

    /// One turn of the pump: the application named is taken, its window looked for or, at the
    /// pump's tick and whenever its capture changes size or ends, read and followed, and the
    /// size the viewer asked for passed on. Returns whether the loop has something new.
    pub(super) fn turn(&mut self, feed: &DirectFeed) -> bool {
        let now = Instant::now();
        let mut has_news = self.take_asked(now);
        if self.lane.has_frame.swap(false, Ordering::AcqRel) {
            self.follower.frame_encoded();
        }
        has_news |= self.lane.has_icon.swap(false, Ordering::AcqRel);
        if self.app.is_none() || self.follower.is_ended() {
            return has_news;
        }
        if self.target.is_none() {
            has_news |= self.look(now);
        }
        if self.target.is_some() && self.is_follow_due(now) {
            has_news |= self.follow(feed, now);
            self.resize(feed);
        }
        has_news
    }

    /// Gives the encoder the window's pictures, or holds them, as the last read said: after the
    /// pump gave the encoder the window's size, so no picture of it is encoded at another.
    pub(super) fn apply_hold(&self) {
        self.lane.set_hold(self.is_held);
    }

    /// Whether the window is to be read now: once a tick, and at once when its capture has
    /// another size or has ended, never for each input packet.
    fn is_follow_due(&self, now: Instant) -> bool {
        let is_ticked = self
            .followed_at
            .is_none_or(|at| now.duration_since(at) >= PUMP_TICK);
        let changed = |status: CaptureStatus| {
            let followed = self.followed_status.unwrap_or_default();
            status.size != followed.size
                || status.is_closed != followed.is_closed
                || status.has_failed != followed.has_failed
        };
        is_ticked || self.lane.status().is_some_and(changed)
    }

    /// Takes what the loop asked for; whether the viewer is owed the opening state.
    fn take_asked(&mut self, now: Instant) -> bool {
        let (app, reads_icon, size) = {
            let mut mailbox = self.lane.mailbox();
            (mailbox.app.take(), mailbox.reads_icon, mailbox.size.take())
        };
        self.size = size.or(self.size);
        let Some(app) = app.filter(|_| self.app.is_none()) else {
            return false;
        };
        self.app = Some((app, now));
        self.reads_icon = reads_icon;
        crate::direct_media::log_note("capture_app_window requested");
        let opening = self.follower.opening();
        self.tell(opening)
    }

    /// Leaves `state` for the loop; whether there was one.
    fn tell(&self, state: Option<State>) -> bool {
        let Some(state) = state else {
            return false;
        };
        self.lane.mailbox().state = Some(state);
        true
    }

    /// Ends the window's session for `reason`: nothing more is shown or taken, and its capture
    /// stops.
    fn end(&mut self, reason: EndReason) -> bool {
        let ended = self.follower.end(reason);
        self.lane.aim.set(None);
        self.is_held = true;
        self.lane.stop_capture();
        self.tell(ended.state)
    }

    /// Looks for the window of the application named, at most every [`LOOK_INTERVAL`]; one
    /// found is restored if minimised, asked to the front, and captured. Whether the loop has
    /// news.
    fn look(&mut self, now: Instant) -> bool {
        if self
            .looked_at
            .is_some_and(|at| now.duration_since(at) < LOOK_INTERVAL)
        {
            return false;
        }
        self.looked_at = Some(now);
        let Some((app, opened_at)) = &self.app else {
            return false;
        };
        let windows = rules::top_windows(false);
        let waited = now.duration_since(*opened_at);
        let handle = match rules::find(&windows, app, waited) {
            Finding::Found(handle) => handle,
            Finding::Waiting => return false,
            Finding::TimedOut => return self.end(EndReason::NoWindow),
        };
        let Some(window) = windows.iter().find(|window| window.handle == handle) else {
            return false;
        };
        let found = format!("capture_app_window found ms={}", waited.as_millis());
        crate::direct_media::log_note(&found);
        rules::activate(handle);
        let capture = match WindowCapture::open(handle) {
            Ok(capture) => capture,
            Err(_) => {
                crate::direct_media::log_note("capture_app_window capture=unavailable");
                return self.end(EndReason::CaptureFailed);
            }
        };
        // The encoder's size until the capture gives its first picture.
        self.lane.note_frame(window.frame);
        self.lane.start_capture(capture);
        self.target = Some(Target {
            handle,
            thread: window.thread,
            process: window.process,
            app_process: AppProcess::open(window.process),
        });
        false
    }

    /// Reads the window and follows it; whether the loop has news.
    fn follow(&mut self, feed: &DirectFeed, now: Instant) -> bool {
        self.followed_at = Some(now);
        let status = self.lane.status();
        self.followed_status = status;
        let Some(target) = &self.target else {
            return false;
        };
        let (handle, thread, process) = (target.handle, target.thread, target.process);
        let Some(status) = status.filter(|status| !status.has_failed) else {
            crate::direct_media::log_note("capture_app_window capture=failed");
            return self.end(EndReason::CaptureFailed);
        };
        let reading = read(target, status);
        if let Reading::Seen(seen) = &reading {
            self.lane.note_frame(seen.frame);
        }
        self.follow_output(feed, handle);
        let followed = self.follower.follow(self.origin.elapsed(), reading);
        // The window's own menus, popups and dialogs take pointer events only where capture
        // shows them.
        let shows_owned = status.shows_owned;
        let aimed = followed.shown.map(|frame| Aimed {
            aim: Aim {
                handle,
                frame,
                shows_owned,
            },
            thread,
        });
        self.lane.aim.set(aimed);
        self.is_held = followed.shown.is_none();
        if self.follower.is_ended() {
            self.lane.stop_capture();
        }
        let is_shown = followed
            .state
            .as_ref()
            .is_some_and(|state| state.phase == Phase::Shown);
        if is_shown && self.reads_icon && !self.is_icon_asked {
            self.is_icon_asked = true;
            start_icon(Arc::downgrade(&self.lane), process);
        }
        self.tell(followed.state)
    }

    /// Asks Desktop Duplication, which input is bound to, to show the output that holds most of
    /// the window when that is another than the one it shows, once for each output the window
    /// moves to. While the switch runs, input lands nowhere; the picture goes on.
    fn follow_output(&mut self, feed: &DirectFeed, handle: u64) {
        let shows = feed.output();
        let Some(holding) = rules::output_holding(handle, shows) else {
            return;
        };
        if shows.is_none() || shows == Some(holding) || self.asked_output == Some(holding) {
            return;
        }
        self.asked_output = Some(holding);
        feed.show(holding);
    }

    /// Passes on the size the viewer asked for, once the window can take it. A window that
    /// cannot (maximised, minimised, of a fixed size, of more rights than the host) keeps its
    /// size, and its picture is scaled into the viewer's box, said once.
    fn resize(&mut self, feed: &DirectFeed) {
        let (Some(target), Some(size)) = (&self.target, self.size.take()) else {
            return;
        };
        let Read::Window(window) = rules::read_window(target.handle, target.thread) else {
            return;
        };
        let Some(work) = rules::work_area(output_rect(feed)) else {
            return;
        };
        let frame = rules::sized(window.frame, work, size, window.dpi);
        let moved = match frame {
            Some(frame) if window.is_resizable => rules::move_window(target.handle, frame),
            Some(_) => Moved::Refused,
            None => return,
        };
        if moved != Moved::Asked && !self.has_said_refused {
            self.has_said_refused = true;
            crate::direct_media::log_note("capture_app_window resize=refused fallback=scale");
        }
    }
}

/// The output Desktop Duplication shows, in desktop pixels.
fn output_rect(feed: &DirectFeed) -> Rect {
    let geometry = feed.display().geometry;
    let end = |start: i32, length: u32| {
        i32::try_from(i64::from(start) + i64::from(length)).unwrap_or(start)
    };
    Rect {
        left: geometry.left,
        top: geometry.top,
        right: end(geometry.left, geometry.width),
        bottom: end(geometry.top, geometry.height),
    }
}

/// What a read of `target`, whose capture stands as `status`, finds. A window the system says
/// is gone, or capture says closed, is gone: closed, or its application quit when its process
/// has ended.
fn read(target: &Target, status: CaptureStatus) -> Reading {
    let gone = || {
        let has_quit = target
            .app_process
            .as_ref()
            .and_then(AppProcess::has_exited)
            .unwrap_or(false);
        Reading::Gone { has_quit }
    };
    if status.is_closed {
        return gone();
    }
    match rules::read_window(target.handle, target.thread) {
        Read::Window(window) => Reading::Seen(Seen {
            frame: window.frame,
            dpi: window.dpi,
            is_on_screen: window.is_on_screen,
            captured: status.size,
            title: window.title,
        }),
        Read::Gone => gone(),
        Read::Failed => Reading::Unreadable,
    }
}

/// Makes the icon of the program of `process` on a thread of its own, since it reads the disk,
/// and leaves it for the loop of a session that is still there. A session whose icon cannot be
/// made goes on with none.
fn start_icon(lane: Weak<AppLane>, process: u32) {
    let started = std::thread::Builder::new()
        .name("rdx-app-icon".to_owned())
        .spawn(move || {
            let icon = ICON_EDGES
                .into_iter()
                .find_map(|edge| rules::icon(process, edge));
            if icon.is_none() {
                crate::direct_media::log_note("app window: the application's icon was not made");
            }
            let Some(lane) = lane.upgrade() else {
                return;
            };
            lane.mailbox().icon = icon;
            lane.has_icon.store(true, Ordering::Release);
            lane.bell.ring();
        });
    if started.is_err() {
        crate::direct_media::log_note("app window: the icon's thread did not start");
    }
}
