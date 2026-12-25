//! The macOS host's application window (the app-stream design): the platform the session's loop
//! turns its app-window machine with, over a mailbox the main thread serves, and the main
//! thread's turn, which hands the application to the native session before capture starts,
//! passes on the size the viewer asks for and reads the window's state. Once the window shows, a
//! thread of its own makes the application's icon for a viewer that reads it. The application,
//! the window's title and the icon stay in memory and in the session's messages; logs carry
//! fixed words only.

use super::Shared;
use rdx_host::app_window::AppWindowPlatform;
use rdx_input::app_window::{
    fit_title, EndReason, Icon, Phase, Size, State, MAX_ICON_BYTES, MAX_POINTS,
};
use std::{
    ffi::{c_void, CString},
    sync::{atomic::Ordering, Arc, Weak},
};

/// The edges, in pixels, the icon is made at, the first that fits [`MAX_ICON_BYTES`] going.
const ICON_EDGES: [u16; 2] = [64, 32];

/// What the session's loop and the main thread hand each other about the window.
#[derive(Default)]
pub(super) struct AppWindowMailbox {
    /// The session settled `app-window`: capture starts only once the application was handed
    /// to the native session.
    is_negotiated: bool,
    /// The application the viewer named, until the main thread hands it on.
    app: Option<String>,
    /// The main thread handed the application to the native session.
    is_handed: bool,
    /// The size the loop asked for, until the main thread passes it on.
    size: Option<Size>,
    /// A state the main thread read that the loop has not taken.
    state: Option<State>,
    /// The native state's revision last read; 0 before the first.
    revision: u64,
    /// The application the viewer named, kept for its icon.
    bundle: Option<String>,
    /// The viewer reads APP_ICON.
    reads_icon: bool,
    /// The icon's thread was started: it is made once a session.
    is_icon_asked: bool,
    /// The icon that thread made, until the loop takes it.
    icon: Option<Icon>,
}

/// `rdx_desktop_app_state` of desktop_capture.h.
#[repr(C)]
struct NativeAppState {
    revision: u64,
    phase: u32,
    reason: u32,
    width_pt: u32,
    height_pt: u32,
    scale_percent: u32,
    title_bar_pt: u32,
    title: [u8; 256],
}

impl Default for NativeAppState {
    fn default() -> Self {
        Self {
            revision: 0,
            phase: 0,
            reason: 0,
            width_pt: 0,
            height_pt: 0,
            scale_percent: 0,
            title_bar_pt: 0,
            title: [0; 256],
        }
    }
}

/// `rdx_desktop_app` of desktop_capture.h.
#[repr(C)]
struct NativeApp {
    id: [u8; 256],
    name: [u8; 256],
    running: u32,
}

extern "C" {
    fn rdx_video_session_open_app(owner: *mut c_void, bundle: *const std::ffi::c_char) -> u32;
    fn rdx_video_session_app_size(owner: *mut c_void, width_pt: u32, height_pt: u32) -> u32;
    fn rdx_video_session_app_state(owner: *mut c_void, state: *mut NativeAppState) -> u32;
    fn rdx_video_app_list(apps: *mut NativeApp, capacity: u32) -> u32;
    fn rdx_video_app_icon(
        bundle: *const std::ffi::c_char,
        edge_px: u32,
        png: *mut u8,
        capacity: u32,
    ) -> u32;
}

/// The text of a NUL-terminated buffer, None when it is not UTF-8.
fn text_of(buffer: &[u8]) -> Option<&str> {
    let end = buffer.iter().position(|byte| *byte == 0)?;
    std::str::from_utf8(&buffer[..end]).ok()
}

/// The window's state as native reports it; None for a phase, reason or size this version does
/// not carry.
fn state_of(native: &NativeAppState) -> Option<State> {
    let reason = u8::try_from(native.reason).ok();
    let phase = match native.phase {
        0 => Phase::Opening,
        1 => Phase::Shown,
        2 => Phase::Ended(reason.and_then(EndReason::from_wire)?),
        _ => return None,
    };
    let points = |value: u32| {
        u16::try_from(value)
            .ok()
            .filter(|points| *points <= MAX_POINTS)
    };
    Some(State {
        phase,
        width_pt: points(native.width_pt)?,
        height_pt: points(native.height_pt)?,
        scale_percent: u16::try_from(native.scale_percent).ok()?,
        title_bar_pt: points(native.title_bar_pt)?,
        title: fit_title(text_of(&native.title)?).to_owned(),
    })
}

impl Shared {
    fn app_window_mailbox(&self) -> std::sync::MutexGuard<'_, AppWindowMailbox> {
        self.app_window
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Admission settled `app-window` for this session, or did not.
    pub(super) fn settle_app_window(&self, is_negotiated: bool) {
        self.app_window_mailbox().is_negotiated = is_negotiated;
    }

    pub(crate) fn shows_app_window(&self) -> bool {
        self.app_window_mailbox().is_negotiated
    }

    /// Whether capture waits for the application: the session settled `app-window` and the
    /// main thread has not handed the application on yet.
    pub(super) fn holds_capture_for_app(&self) -> bool {
        let mailbox = self.app_window_mailbox();
        mailbox.is_negotiated && !mailbox.is_handed
    }
}

impl AppWindowPlatform for Shared {
    fn open(&self, app: &str, reads_icon: bool) {
        let mut mailbox = self.app_window_mailbox();
        mailbox.app = Some(app.to_owned());
        mailbox.bundle = Some(app.to_owned());
        mailbox.reads_icon = reads_icon;
    }

    fn resize(&self, size: Size) {
        self.app_window_mailbox().size = Some(size);
    }

    fn take_state(&self) -> Option<State> {
        self.app_window_mailbox().state.take()
    }

    fn take_icon(&self) -> Option<Icon> {
        self.app_window_mailbox().icon.take()
    }
}

/// The main thread's turn before the native session's tick: the application goes to the native
/// session before its capture is made, and the size the viewer asked for after it. A session
/// whose application the native session does not take is stopped.
pub(super) fn hand_app_window(shared: &Shared, native: *mut c_void) {
    let (app, size) = {
        let mut mailbox = shared.app_window_mailbox();
        if !mailbox.is_negotiated {
            return;
        }
        let app = if mailbox.is_handed {
            None
        } else {
            mailbox.app.take()
        };
        (app, mailbox.size.take())
    };
    if let Some(app) = app {
        let is_taken = std::ffi::CString::new(app).is_ok_and(
            |bundle| unsafe { rdx_video_session_open_app(native, bundle.as_ptr()) } == 0,
        );
        if !is_taken {
            crate::direct_media::log_note(
                "app window: the native session did not take the application",
            );
            shared.stop();
            return;
        }
        shared.app_window_mailbox().is_handed = true;
    }
    if let Some(size) = size {
        let width = u32::from(size.width_pt);
        let height = u32::from(size.height_pt);
        let _ = unsafe { rdx_video_session_app_size(native, width, height) };
    }
}

/// The main thread's turn after the native session's tick: a window state of a new revision is
/// left for the loop, which is woken for it. The first shown state starts the icon's thread for
/// a viewer that reads it.
pub(super) fn read_app_window(shared: &Arc<Shared>, native: *mut c_void) {
    if !shared.app_window_mailbox().is_negotiated || shared.stopping.load(Ordering::Acquire) {
        return;
    }
    let mut native_state = NativeAppState::default();
    if unsafe { rdx_video_session_app_state(native, &mut native_state) } != 0 {
        return;
    }
    let mut mailbox = shared.app_window_mailbox();
    if native_state.revision == mailbox.revision {
        return;
    }
    mailbox.revision = native_state.revision;
    let Some(state) = state_of(&native_state) else {
        return;
    };
    let is_icon_due = state.phase == Phase::Shown && mailbox.reads_icon && !mailbox.is_icon_asked;
    mailbox.is_icon_asked |= is_icon_due;
    let bundle = mailbox.bundle.clone().filter(|_| is_icon_due);
    mailbox.state = Some(state);
    drop(mailbox);
    shared.wake_sender();
    if let Some(bundle) = bundle {
        start_icon(Arc::downgrade(shared), bundle);
    }
}

/// Makes the icon of `bundle` on a thread of its own, since it reads the disk, and leaves it
/// for the loop of a session that is still there, which is woken for it. A session whose icon
/// cannot be made goes on with none.
fn start_icon(shared: Weak<Shared>, bundle: String) {
    let started = std::thread::Builder::new()
        .name("rdx-app-icon".to_owned())
        .spawn(move || {
            let icon = make_icon(&bundle);
            if icon.is_none() {
                crate::direct_media::log_note("app window: the application's icon was not made");
            }
            let Some(shared) = shared.upgrade() else {
                return;
            };
            shared.app_window_mailbox().icon = icon;
            shared.wake_sender();
        });
    if started.is_err() {
        crate::direct_media::log_note("app window: the icon's thread did not start");
    }
}

/// The application's icon as a PNG at the first of [`ICON_EDGES`] that fits
/// [`MAX_ICON_BYTES`]; None when the host has no icon for it. Never on the main thread.
fn make_icon(bundle: &str) -> Option<Icon> {
    let bundle = CString::new(bundle).ok()?;
    let capacity = u32::try_from(MAX_ICON_BYTES).ok()?;
    let mut png = vec![0; MAX_ICON_BYTES];
    ICON_EDGES.into_iter().find_map(|edge_px| {
        let length = unsafe {
            rdx_video_app_icon(
                bundle.as_ptr(),
                u32::from(edge_px),
                png.as_mut_ptr(),
                capacity,
            )
        };
        let length = usize::try_from(length).ok()?;
        (1..=MAX_ICON_BYTES).contains(&length).then(|| Icon {
            png: png[..length].to_vec(),
            edge_px,
        })
    })
}

/// The most applications one list asks the native side for: more than an answer carries, so
/// that the answer can say there were more.
const NATIVE_LIST: usize = rdx_session::MAX_APPS + 1;

/// The applications this Mac can open for a session, as admission answers a peer it let in
/// that asked for them: running ones first, and whether the Mac has more than these. Entries
/// that are not UTF-8 are left out, and admission leaves out any other that breaks the list's
/// rules. It reads the disk: never on the main thread.
pub(crate) fn host_apps() -> (Vec<rdx_session::HostApp>, bool) {
    let mut listed: Vec<NativeApp> = (0..NATIVE_LIST)
        .map(|_| NativeApp {
            id: [0; 256],
            name: [0; 256],
            running: 0,
        })
        .collect();
    let capacity = u32::try_from(listed.len()).unwrap_or(0);
    let count = unsafe { rdx_video_app_list(listed.as_mut_ptr(), capacity) };
    let count = usize::try_from(count).unwrap_or(0).min(NATIVE_LIST);
    listed.truncate(count);
    let apps: Vec<_> = listed
        .iter()
        .filter_map(|app| {
            Some(rdx_session::HostApp {
                id: text_of(&app.id)?.to_owned(),
                name: text_of(&app.name)?.to_owned(),
                is_running: app.running != 0,
            })
        })
        .collect();
    // A full list may have stopped short of the Mac's, and an entry left out is still an
    // application the Mac has.
    let has_more = count == NATIVE_LIST || apps.len() < count;
    (apps, has_more)
}
