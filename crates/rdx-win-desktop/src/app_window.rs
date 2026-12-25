//! One application's window in place of the desktop on a Windows host (the app-stream design,
//! docs/superpowers/specs/2026-10-17-app-stream-design.md; docs/direct.md §21.16): which
//! applications the host lists and which window a session shows, where the viewer's input lands
//! and when it is dropped, and what the viewer is told of the window. These rules are pure and
//! run on any platform; `win.rs` reads and moves the windows they rest on, and `capture.rs`
//! captures the window itself (Windows.Graphics.Capture), on Windows only.
//!
//! Rectangles are in desktop pixels, the primary output's top-left at 0, 0, right and bottom
//! edges out, as Windows gives them to a per-monitor DPI aware process. An application is named
//! by its program's file name in lower case (`notepad.exe`), which APP_OPEN carries as it carries
//! a bundle identifier. Names, file names and titles stay in memory and in the session's
//! messages: nothing here logs them, and no type here prints them.

use rdx_input::app_window::{
    fit_title, is_bundle_identifier, EndReason, Icon, Phase, Size, State, MAX_ICON_BYTES,
    MAX_ICON_PIXELS, MAX_POINTS,
};
use rdx_input::{Edge, Point};
use std::time::Duration;

/// How long a session waits from its APP_OPEN for a window of the application it named.
pub const WINDOW_WAIT: Duration = Duration::from_secs(10);
/// How long a window may be shown without a frame of it encoded before its session ends.
pub const FIRST_FRAME_WAIT: Duration = Duration::from_secs(8);
/// A window smaller than this many points on an axis is not shown (as on a Mac).
pub const MIN_WINDOW_POINTS: i64 = 64;
/// The DPI Windows shows at 100 %.
const BASE_DPI: i64 = 96;
/// HID usages of the Windows logo keys, whose presses the shell takes, never the window.
const LOGO_KEYS: [u16; 2] = [0xe3, 0xe7];
/// HID usage of Print Screen, which opens the shell's snipping overlay.
const PRINT_SCREEN: u16 = 0x46;
/// HID usages of Esc and Tab, and of the left and right Ctrl and Alt keys.
const ESCAPE: u16 = 0x29;
const TAB: u16 = 0x2b;
const CTRL_KEYS: [u16; 2] = [0xe0, 0xe4];
const ALT_KEYS: [u16; 2] = [0xe2, 0xe6];

/// A rectangle in desktop pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(self) -> i64 {
        i64::from(self.right) - i64::from(self.left)
    }

    pub fn height(self) -> i64 {
        i64::from(self.bottom) - i64::from(self.top)
    }

    fn has_area(self) -> bool {
        self.width() > 0 && self.height() > 0
    }

    /// Whether the point lies inside, the left and top edges in and the right and bottom out.
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// The identifier a session names an application by: its program's file name in lower case,
/// when APP_OPEN can carry that (ASCII letters, digits, `-` and `.`); None for any other.
pub fn app_id(file_name: &str) -> Option<String> {
    let id = file_name.to_ascii_lowercase();
    is_bundle_identifier(&id).then_some(id)
}

/// One top-level window as the host's list reads it.
#[derive(Clone)]
pub struct TopWindow {
    /// Its handle, as a number.
    pub handle: u64,
    /// The process of the application it shows: the window's own, or for a Store app, the
    /// process of the app its frame hosts.
    pub process: u32,
    /// The thread that made the window: its menus and popups are of the same thread.
    pub thread: u32,
    /// The file name of that process's program, such as `Notepad.exe`; empty when unreadable.
    pub file_name: String,
    /// What the program's file calls itself (its file description); empty when it says nothing.
    pub description: String,
    pub frame: Rect,
    /// Its DPI, 0 when unknown.
    pub dpi: u32,
    pub is_minimized: bool,
}

/// An application the host lists for a session to name.
#[derive(Clone, PartialEq, Eq)]
pub struct ListedApp {
    pub id: String,
    pub name: String,
}

/// The name the host shows for the application of `window`: its program's description, else
/// its file name without `.exe`.
fn app_name(window: &TopWindow) -> String {
    let described = window.description.trim();
    if !described.is_empty() {
        return described.to_owned();
    }
    let file_name = window.file_name.as_str();
    let cut = file_name.len().saturating_sub(4);
    match file_name.get(cut..) {
        Some(extension) if cut > 0 && extension.eq_ignore_ascii_case(".exe") => {
            file_name[..cut].to_owned()
        }
        _ => file_name.to_owned(),
    }
}

/// The applications the host can show a window of, from the windows the taskbar would show, in
/// z-order (`top_windows`): one entry for each application that has an identifier ([`app_id`]),
/// each identifier once, by name. Every one runs: a Windows host opens nothing that is not
/// already running.
pub fn listed_apps(windows: &[TopWindow]) -> Vec<ListedApp> {
    let mut apps: Vec<ListedApp> = Vec::new();
    for window in windows {
        let Some(id) = app_id(&window.file_name) else {
            continue;
        };
        if apps.iter().all(|app| app.id != id) {
            let name = app_name(window);
            apps.push(ListedApp { id, name });
        }
    }
    apps.sort_by(|one, other| {
        let names = one.name.to_lowercase().cmp(&other.name.to_lowercase());
        names.then_with(|| one.id.cmp(&other.id))
    });
    apps
}

/// Points of `pixels` at `dpi`, rounded; `dpi` 0 is taken as 100 %.
pub fn to_points(pixels: i64, dpi: u32) -> i64 {
    let dpi = dpi_or_base(dpi);
    (pixels * BASE_DPI + dpi / 2).div_euclid(dpi)
}

/// Pixels of `points` at `dpi`, rounded; `dpi` 0 is taken as 100 %.
pub fn to_pixels(points: i64, dpi: u32) -> i64 {
    (points * dpi_or_base(dpi) + BASE_DPI / 2).div_euclid(BASE_DPI)
}

fn dpi_or_base(dpi: u32) -> i64 {
    match dpi {
        0 => BASE_DPI,
        dpi => i64::from(dpi),
    }
}

/// Pixels per point in hundredths at `dpi`: 100 at 96 DPI and when it is unknown.
pub fn scale_percent(dpi: u32) -> u16 {
    u16::try_from(dpi_or_base(dpi) * 100 / BASE_DPI).unwrap_or(u16::MAX)
}

fn is_large_enough(window: &TopWindow) -> bool {
    let points = |pixels| to_points(pixels, window.dpi);
    points(window.frame.width()) >= MIN_WINDOW_POINTS
        && points(window.frame.height()) >= MIN_WINDOW_POINTS
}

/// The window a session for `app` shows, from the windows the taskbar would show, in z-order:
/// the front-most of that application at least [`MIN_WINDOW_POINTS`] each way, else its
/// front-most minimised one, which the host restores. `app` is matched without regard to case.
pub fn pick<'a>(windows: &'a [TopWindow], app: &str) -> Option<&'a TopWindow> {
    let is_of_app = |window: &&TopWindow| {
        app_id(&window.file_name).is_some_and(|id| id.eq_ignore_ascii_case(app))
    };
    let mut minimized = None;
    for window in windows.iter().filter(is_of_app) {
        if window.is_minimized {
            minimized = minimized.or(Some(window));
        } else if is_large_enough(window) {
            return Some(window);
        }
    }
    minimized
}

/// How the search for a session's window stands after waiting `waited` since its APP_OPEN.
#[derive(Debug, PartialEq, Eq)]
pub enum Finding {
    /// The window, by its handle.
    Found(u64),
    /// None yet: look again.
    Waiting,
    /// None within [`WINDOW_WAIT`]: the session ends as `no_window`.
    TimedOut,
}

/// Looks among `windows` for the one a session for `app` shows ([`pick`]).
pub fn find(windows: &[TopWindow], app: &str, waited: Duration) -> Finding {
    match pick(windows, app) {
        Some(window) => Finding::Found(window.handle),
        None if waited >= WINDOW_WAIT => Finding::TimedOut,
        None => Finding::Waiting,
    }
}

/// Where the viewer's input lands while the window is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aim {
    /// The window shown, by its handle.
    pub handle: u64,
    /// Its frame as drawn, which the picture shows whole and the viewer's points map onto.
    pub frame: Rect,
    /// Capture shows the windows of its own that are windows by themselves (menus, popups,
    /// dialogs): only then do they take pointer events.
    pub shows_owned: bool,
}

/// Where `point`, 0..65535 on each axis of the picture, lands on `frame`: 0 on its first pixel
/// and 65535 on its last, so no point falls outside it.
pub fn pixel_of(frame: Rect, point: Point) -> Option<(i32, i32)> {
    let axis = |start: i32, pixels: i64, at: u16| {
        let pixel = i64::from(start) + i64::from(at) * (pixels - 1) / i64::from(u16::MAX);
        (pixels >= 1)
            .then_some(pixel)
            .and_then(|pixel| i32::try_from(pixel).ok())
    };
    Some((
        axis(frame.left, frame.width(), point.x)?,
        axis(frame.top, frame.height(), point.y)?,
    ))
}

/// What takes a pointer event at a point, as the system says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// The window shown itself.
    Window,
    /// One of its own that is a window by itself: one it owns of its own process, or a popup of
    /// its thread (a menu, a tooltip, a list that drops down).
    Owned,
    /// Another window.
    Other,
    /// The system could not say.
    Unknown,
}

/// Where a pointer event at `point` goes: onto the window, when that pixel lies on `bound`, the
/// output input is bound to, and the window takes it there (`hit`), or one of its own does while
/// capture shows those ([`Aim::shows_owned`]). None drops it: no window is shown, the pixel is on
/// another output, or another window, one the system cannot name, or one of its own the viewer
/// cannot see would take it: input never reaches what the picture does not show. A button
/// release lands by the same rule; one that lands nowhere is still sent, where the pointer is
/// ([`button_step`]).
pub fn pointer_target(
    aim: Option<&Aim>,
    bound: Rect,
    point: Point,
    hit: impl FnOnce(i32, i32) -> Hit,
) -> Option<(i32, i32)> {
    let aim = aim?;
    let (x, y) = pixel_of(aim.frame, point)?;
    let is_taken = |hit| match hit {
        Hit::Window => true,
        Hit::Owned => aim.shows_owned,
        Hit::Other | Hit::Unknown => false,
    };
    (bound.contains(x, y) && is_taken(hit(x, y))).then_some((x, y))
}

/// What a button event does once where it lands is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonStep {
    /// It is sent: where it landed, which the pointer moved to, or for a release that landed
    /// nowhere, where the pointer is.
    Send,
    /// Nothing is sent.
    Drop,
}

/// What a button event of `edge` does when it `lands` ([`pointer_target`]) or not: a press
/// that lands nowhere is dropped, and a release always goes, where the pointer is when it lands
/// nowhere, so a drag that ends over another window lets go in the window and no button stays
/// held.
pub fn button_step(edge: Edge, lands: bool) -> ButtonStep {
    match (edge, lands) {
        (Edge::Down, false) => ButtonStep::Drop,
        _ => ButtonStep::Send,
    }
}

/// Which window is in front, as the system says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Front {
    /// The window shown itself.
    Window,
    /// One of its own that is a window by itself ([`Hit::Owned`]).
    Owned,
    /// Another window, or none.
    Other,
}

/// Whether a key press goes to the system: only while a window is shown and it is in front
/// (`front`), or one of its own windows is while capture shows those ([`Aim::shows_owned`]), and
/// never one the shell takes ([`is_shell_shortcut`]) with the keys the session holds (`is_held`,
/// by HID usage). A release is not judged here: one of a key the session holds always goes.
pub fn key_admitted(
    aim: Option<&Aim>,
    usage: u16,
    is_held: impl Fn(u16) -> bool,
    front: impl FnOnce() -> Front,
) -> bool {
    let Some(aim) = aim else {
        return false;
    };
    !is_shell_shortcut(usage, is_held) && is_taken_front(aim, front())
}

/// Whether keys go to `front`, the window in front: the window shown, or one of its own the
/// picture shows.
pub fn is_taken_front(aim: &Aim, front: Front) -> bool {
    match front {
        Front::Window => true,
        Front::Owned => aim.shows_owned,
        Front::Other => false,
    }
}

/// Whether a press of `usage`, with the keys `is_held`, is one the shell takes from whatever
/// window is in front: a Windows logo key, Print Screen (the snipping overlay), Esc while Ctrl
/// or Alt is held (Start, Task Manager, the next window) or Tab while Alt is held (the window
/// switcher).
fn is_shell_shortcut(usage: u16, is_held: impl Fn(u16) -> bool) -> bool {
    let is_any_held = |keys: [u16; 2]| keys.into_iter().any(&is_held);
    LOGO_KEYS.contains(&usage)
        || usage == PRINT_SCREEN
        || usage == ESCAPE && (is_any_held(CTRL_KEYS) || is_any_held(ALT_KEYS))
        || usage == TAB && is_any_held(ALT_KEYS)
}

/// The frame an APP_WINDOW_SIZE asks for: `size` at `dpi`, at most `work`'s own, keeping the
/// window's top-left unless that leaves part of it outside `work`, when it moves back onto it
/// (as on a Mac). None for a work area without pixels.
pub fn sized(frame: Rect, work: Rect, size: Size, dpi: u32) -> Option<Rect> {
    if !work.has_area() {
        return None;
    }
    let width = to_pixels(i64::from(size.width_pt), dpi).clamp(1, work.width());
    let height = to_pixels(i64::from(size.height_pt), dpi).clamp(1, work.height());
    let place = |at: i32, start: i32, end: i32, length: i64| {
        let at = i64::from(at).min(i64::from(end) - length);
        i32::try_from(at.max(i64::from(start))).ok()
    };
    let left = place(frame.left, work.left, work.right, width)?;
    let top = place(frame.top, work.top, work.bottom, height)?;
    Some(Rect {
        left,
        top,
        right: i32::try_from(i64::from(left) + width).ok()?,
        bottom: i32::try_from(i64::from(top) + height).ok()?,
    })
}

/// What one read of the window a session shows found.
pub enum Reading {
    /// The window is gone: closed, or its application quit (`has_quit`).
    Gone {
        has_quit: bool,
    },
    /// It could not be read now: nothing is shown and input lands nowhere until a read works.
    Unreadable,
    Seen(Seen),
}

/// The window as one read found it.
pub struct Seen {
    pub frame: Rect,
    /// Its DPI, 0 when unknown.
    pub dpi: u32,
    /// Neither minimised nor cloaked.
    pub is_on_screen: bool,
    /// The size of the newest picture capture gave of it, in pixels; None before the first.
    pub captured: Option<(u32, u32)>,
    pub title: String,
}

/// What the host does after a read.
#[derive(Debug, PartialEq, Eq)]
pub struct Followed {
    /// The window's frame while it is shown: capture hands the encoder its pictures and input
    /// aims at it. None holds the picture the viewer has and drops every pointer event and key
    /// press.
    pub shown: Option<Rect>,
    /// The state the viewer is owed, when it changed.
    pub state: Option<State>,
}

impl Followed {
    fn held(state: Option<State>) -> Self {
        Self { shown: None, state }
    }
}

/// The window of one session, as the host follows it from its first read to its end: what the
/// viewer was last told, when it was first shown and whether a frame of it was encoded since,
/// and whether it ended.
#[derive(Default)]
pub struct Follower {
    told: Option<State>,
    shown_at: Option<Duration>,
    has_frame: bool,
    is_ended: bool,
}

/// A state of `phase` with nothing else known.
fn bare(phase: Phase) -> State {
    State {
        phase,
        width_pt: 0,
        height_pt: 0,
        scale_percent: 0,
        title_bar_pt: 0,
        title: String::new(),
    }
}

impl Follower {
    pub fn new() -> Self {
        Self::default()
    }

    /// `state`, unless the viewer was told it last.
    fn tell(&mut self, state: State) -> Option<State> {
        if self.told.as_ref() == Some(&state) {
            return None;
        }
        self.told = Some(state.clone());
        Some(state)
    }

    /// The application was named and its window is looked for: the viewer is told so, once.
    pub fn opening(&mut self) -> Option<State> {
        if self.is_ended || self.told.is_some() {
            return None;
        }
        self.tell(bare(Phase::Opening))
    }

    /// The window's session ends for `reason`: nothing more is shown or taken, and the viewer
    /// is told why, once.
    pub fn end(&mut self, reason: EndReason) -> Followed {
        if self.is_ended {
            return Followed::held(None);
        }
        self.is_ended = true;
        Followed::held(self.tell(bare(Phase::Ended(reason))))
    }

    pub fn is_ended(&self) -> bool {
        self.is_ended
    }

    /// A frame of the window was encoded.
    pub fn frame_encoded(&mut self) {
        self.has_frame = true;
    }

    /// What `reading`, made at `now` (any monotonic clock), means. A window off screen, or one
    /// that could not be read, keeps its last picture and takes no input. A window shown for
    /// [`FIRST_FRAME_WAIT`] with no frame encoded ends as `capture_failed`.
    pub fn follow(&mut self, now: Duration, reading: Reading) -> Followed {
        if self.is_ended {
            return Followed::held(None);
        }
        let seen = match reading {
            Reading::Gone { has_quit: true } => return self.end(EndReason::AppQuit),
            Reading::Gone { has_quit: false } => return self.end(EndReason::WindowClosed),
            Reading::Unreadable => return Followed::held(None),
            Reading::Seen(seen) => seen,
        };
        if !seen.is_on_screen {
            return Followed::held(None);
        }
        let shown_at = *self.shown_at.get_or_insert(now);
        if !self.has_frame && now >= shown_at + FIRST_FRAME_WAIT {
            return self.end(EndReason::CaptureFailed);
        }
        let state = self.tell(shown_state(&seen));
        Followed {
            shown: Some(seen.frame),
            state,
        }
    }
}

/// The state of a window `seen` shown: the size of its newest picture, else of its frame, in
/// points at its DPI.
fn shown_state(seen: &Seen) -> State {
    let points = |pixels| {
        let points = to_points(pixels, seen.dpi).clamp(1, i64::from(MAX_POINTS));
        u16::try_from(points).unwrap_or(MAX_POINTS)
    };
    let (width, height) = seen.captured.map_or(
        (seen.frame.width(), seen.frame.height()),
        |(width, height)| (i64::from(width), i64::from(height)),
    );
    State {
        phase: Phase::Shown,
        width_pt: points(width),
        height_pt: points(height),
        scale_percent: scale_percent(seen.dpi),
        // Windows does not say how tall a window's title bar is drawn; 0 means unknown.
        title_bar_pt: 0,
        title: fit_title(&seen.title).to_owned(),
    }
}

/// The application's icon from `bgra`, `edge` pixels square in straight-alpha BGRA rows, as a
/// PNG the wire carries; None when the pixels do not fill the square or the PNG is too long.
/// An icon drawn with no alpha at all (an old one, drawn through its mask) is made opaque, or
/// it would show as nothing.
pub fn icon_of(edge: u16, mut bgra: Vec<u8>) -> Option<Icon> {
    let pixels = usize::from(edge) * usize::from(edge);
    if !(1..=MAX_ICON_PIXELS).contains(&edge) || bgra.len() != pixels * 4 {
        return None;
    }
    if bgra.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
        let (pixels, _) = bgra.as_chunks_mut::<4>();
        pixels.iter_mut().for_each(|pixel| pixel[3] = u8::MAX);
    }
    let png =
        crate::cursor::encode_png_within(u32::from(edge), u32::from(edge), &bgra, MAX_ICON_BYTES)?;
    Some(Icon { png, edge_px: edge })
}

#[cfg(windows)]
mod capture;
#[cfg(windows)]
pub use capture::*;
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;

#[cfg(test)]
mod tests;
