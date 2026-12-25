//! The Windows side of one application's window (`native/app_window.cpp`): the host's
//! top-level windows, one window's frame, title and state, the output that holds it, what a
//! point hits, the foreground, a move, the application's process and its icon. Every call but
//! [`top_windows`] with descriptions and [`icon`] answers at once: none waits on another
//! process. Nothing here logs a name, a path or a title.

use super::{icon_of, Aim, Front, Hit, Rect, TopWindow};
use crate::outputs::OutputKey;
use rdx_input::app_window::Icon;
use std::ffi::c_void;
use std::sync::{Mutex, PoisonError};

/// The most windows one list reads.
pub const MAX_LISTED: usize = 512;

const FLAG_MINIMIZED: u32 = 1 << 1;
const READ_ON_SCREEN: u32 = 1 << 0;
const READ_RESIZABLE: u32 = 1 << 1;

/// `TopWindow` in `app_window.cpp`.
#[repr(C)]
struct NativeTopWindow {
    handle: u64,
    process: u32,
    thread: u32,
    flags: u32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    dpi: u32,
    file_name: [u16; 260],
    description: [u16; 128],
}

const _: () = assert!(std::mem::size_of::<NativeTopWindow>() == 816);

/// `WindowRead` in `app_window.cpp`.
#[repr(C)]
struct NativeRead {
    flags: u32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    dpi: u32,
    title: [u16; 256],
}

const _: () = assert!(std::mem::size_of::<NativeRead>() == 536);

unsafe extern "C" {
    fn rdx_app_window_list(out: *mut NativeTopWindow, capacity: u32, describe: i32) -> u32;
    fn rdx_app_window_read(handle: u64, thread: u32, out: *mut NativeRead) -> i32;
    fn rdx_app_work_area(left: i32, top: i32, right: i32, bottom: i32, work: *mut i32) -> i32;
    fn rdx_app_window_monitor(handle: u64, device: *mut u16) -> i32;
    fn rdx_app_window_hit(handle: u64, thread: u32, x: i32, y: i32) -> i32;
    fn rdx_app_window_front(handle: u64, thread: u32) -> i32;
    fn rdx_app_window_activate(handle: u64);
    fn rdx_app_window_move(handle: u64, left: i32, top: i32, right: i32, bottom: i32) -> i32;
    fn rdx_app_process_open(process: u32) -> *mut c_void;
    fn rdx_app_process_exited(process: *mut c_void) -> i32;
    fn rdx_app_process_close(process: *mut c_void);
    fn rdx_app_icon(process: u32, edge: u32, bgra: *mut u8, length: u32) -> i32;
}

/// The text of a NUL-terminated UTF-16 buffer, with what is not UTF-16 replaced.
fn text_of(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// The windows the taskbar would show, front first: visible, not cloaked, not owned by another
/// window (or one that asks to be shown), not a tool window, titled, and not the shell's
/// desktop or taskbar. With
/// `describe`, each program's description is read too, from the disk: never on a thread that
/// must answer at once.
pub fn top_windows(describe: bool) -> Vec<TopWindow> {
    let mut native: Vec<NativeTopWindow> = (0..MAX_LISTED)
        .map(|_| NativeTopWindow {
            handle: 0,
            process: 0,
            thread: 0,
            flags: 0,
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
            dpi: 0,
            file_name: [0; 260],
            description: [0; 128],
        })
        .collect();
    let capacity = u32::try_from(native.len()).unwrap_or(0);
    // SAFETY: the buffer holds `capacity` entries the native side writes at most.
    let count = unsafe { rdx_app_window_list(native.as_mut_ptr(), capacity, i32::from(describe)) };
    native.truncate(usize::try_from(count).unwrap_or(0).min(MAX_LISTED));
    native
        .iter()
        .map(|window| TopWindow {
            handle: window.handle,
            process: window.process,
            thread: window.thread,
            file_name: text_of(&window.file_name),
            description: text_of(&window.description),
            frame: Rect {
                left: window.left,
                top: window.top,
                right: window.right,
                bottom: window.bottom,
            },
            dpi: window.dpi,
            is_minimized: window.flags & FLAG_MINIMIZED != 0,
        })
        .collect()
}

/// One window as a read found it.
pub struct WindowRead {
    pub frame: Rect,
    pub dpi: u32,
    /// Visible, neither minimised nor cloaked.
    pub is_on_screen: bool,
    /// It takes a new size: it has a sizing border and is neither maximised nor minimised.
    pub is_resizable: bool,
    pub title: String,
}

/// What a read of one window gave.
pub enum Read {
    /// It no longer exists: closed, or another thread's window holds its handle now.
    Gone,
    /// It could not be read now.
    Failed,
    Window(WindowRead),
}

/// The window of `handle`, made by `thread`, now.
pub fn read_window(handle: u64, thread: u32) -> Read {
    let mut native = NativeRead {
        flags: 0,
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
        dpi: 0,
        title: [0; 256],
    };
    // SAFETY: a plain value the native side fills.
    match unsafe { rdx_app_window_read(handle, thread, &mut native) } {
        1 => Read::Window(WindowRead {
            frame: Rect {
                left: native.left,
                top: native.top,
                right: native.right,
                bottom: native.bottom,
            },
            dpi: native.dpi,
            is_on_screen: native.flags & READ_ON_SCREEN != 0,
            is_resizable: native.flags & READ_RESIZABLE != 0,
            title: text_of(&native.title),
        }),
        0 => Read::Gone,
        _ => Read::Failed,
    }
}

/// The work area (no taskbar) of the monitor that `output` is; None when it names none.
pub fn work_area(output: Rect) -> Option<Rect> {
    let mut work = [0i32; 4];
    // SAFETY: four values the native side fills.
    let read = unsafe {
        rdx_app_work_area(
            output.left,
            output.top,
            output.right,
            output.bottom,
            work.as_mut_ptr(),
        )
    };
    (read == 1).then_some(Rect {
        left: work[0],
        top: work[1],
        right: work[2],
        bottom: work[3],
    })
}

/// The output that holds most of the window, when capture can show it by itself: `shown`, the
/// output capture shows now, when it is that one, else one of the outputs listed now. Only a
/// window on another monitor than `shown`'s lists the outputs.
pub fn output_holding(handle: u64, shown: Option<OutputKey>) -> Option<OutputKey> {
    let mut device = [0u16; 32];
    // SAFETY: 32 units the native side fills.
    if unsafe { rdx_app_window_monitor(handle, device.as_mut_ptr()) } != 1 {
        return None;
    }
    if shown.is_some_and(|shown| crate::outputs::is_device(&shown, &device)) {
        return shown;
    }
    crate::outputs::list_selectable_by_device(&device)
}

/// What takes a pointer event at `x`, `y`, desktop pixels.
pub fn hit(handle: u64, thread: u32, x: i32, y: i32) -> Hit {
    // SAFETY: plain values.
    match unsafe { rdx_app_window_hit(handle, thread, x, y) } {
        1 => Hit::Window,
        2 => Hit::Owned,
        0 => Hit::Other,
        _ => Hit::Unknown,
    }
}

/// Which window is in front.
pub fn front(handle: u64, thread: u32) -> Front {
    // SAFETY: plain values.
    match unsafe { rdx_app_window_front(handle, thread) } {
        1 => Front::Window,
        2 => Front::Owned,
        _ => Front::Other,
    }
}

/// Restores the window when it is minimised and asks Windows to bring it to the front, which
/// Windows may refuse.
pub fn activate(handle: u64) {
    // SAFETY: a plain value; the native side checks the window exists.
    unsafe { rdx_app_window_activate(handle) };
}

/// What asking a window to take a frame did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    /// Asked; the window moves when its application gets to it.
    Asked,
    /// Minimised, maximised or of a fixed size: not asked.
    Refused,
    /// It could not be asked (gone, or of more rights than the host).
    Failed,
}

/// Asks the window of `handle` to take `frame`, as drawn.
pub fn move_window(handle: u64, frame: Rect) -> Moved {
    // SAFETY: plain values; the native side checks the window exists.
    match unsafe { rdx_app_window_move(handle, frame.left, frame.top, frame.right, frame.bottom) } {
        1 => Moved::Asked,
        0 => Moved::Refused,
        _ => Moved::Failed,
    }
}

/// An application's process, which says when it has ended.
pub struct AppProcess(*mut c_void);

// SAFETY: a process handle may be waited on and closed from any thread.
unsafe impl Send for AppProcess {}
// SAFETY: waiting with no timeout changes nothing of the handle.
unsafe impl Sync for AppProcess {}

impl AppProcess {
    /// The process `process`; None when it cannot be opened (it has ended, or it is protected).
    pub fn open(process: u32) -> Option<Self> {
        // SAFETY: a plain value.
        let handle = unsafe { rdx_app_process_open(process) };
        (!handle.is_null()).then_some(Self(handle))
    }

    /// Whether it has ended; None when that cannot be told.
    pub fn has_exited(&self) -> Option<bool> {
        // SAFETY: the handle is live until drop.
        match unsafe { rdx_app_process_exited(self.0) } {
            1 => Some(true),
            0 => Some(false),
            _ => None,
        }
    }
}

impl Drop for AppProcess {
    fn drop(&mut self) {
        // SAFETY: the handle is live and closed once.
        unsafe { rdx_app_process_close(self.0) };
    }
}

/// The icon of the program of `process` at `edge` pixels square, as the wire carries it; None
/// when it has none or it would not fit. It reads the disk: never on a thread that must answer
/// at once.
pub fn icon(process: u32, edge: u16) -> Option<Icon> {
    let length = usize::from(edge) * usize::from(edge) * 4;
    let mut bgra = vec![0u8; length];
    let capacity = u32::try_from(length).ok()?;
    // SAFETY: the buffer is `capacity` bytes, which the native side checks against the edge.
    let drawn = unsafe { rdx_app_icon(process, u32::from(edge), bgra.as_mut_ptr(), capacity) };
    (drawn == 1).then(|| icon_of(edge, bgra)).flatten()
}

/// The window input aims at, and the thread whose popups are its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aimed {
    pub aim: Aim,
    pub thread: u32,
}

/// Where a session's input lands, which the host sets after each read of the window it shows
/// and the input worker reads at each event: None while no window is shown, when every pointer
/// event and key press is dropped.
#[derive(Default)]
pub struct WindowAim(Mutex<Option<Aimed>>);

impl WindowAim {
    pub fn set(&self, aimed: Option<Aimed>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = aimed;
    }

    pub fn get(&self) -> Option<Aimed> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
