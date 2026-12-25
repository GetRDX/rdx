//! The presenter library (`native/presenter/include/rdx_presenter_windows.h`) as the shell
//! calls it. The structs mirror the header's; `build.rs` links the library.
//!
//! Every function here but [`Presenter::stats`] is for the window's thread. `close` waits
//! for the library's threads for seconds, so a caller holds no lock and no borrow across it.

use std::ffi::c_void;
use std::ptr::null_mut;

use rdx_viewer_core::frame_sink::{now_us, RdxFrameSink};
use windows::Win32::Foundation::HWND;

use super::bridge::{Event, Inbox};
use super::composition::Tree;
use crate::window::layout::Size;

#[cfg_attr(
    not(feature = "agent-mcp"),
    expect(dead_code, reason = "the headed agent's screenshot is its only caller")
)]
pub mod grab;

/// `rdx_presenter_windows` of the header: opaque.
#[repr(C)]
struct Raw {
    _opaque: [u8; 0],
}

/// `rdx_presenter_windows_display` of the header. The shell fills none of it: the library's
/// window display does, and the library's presenter reads it.
#[repr(C)]
// The fields are read by the library, not by Rust.
#[allow(dead_code)]
struct Display {
    struct_size: u32,
    context: *mut c_void,
    device: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    resize: Option<unsafe extern "C" fn(*mut c_void, u32, u32) -> i32>,
    back_buffer: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    present: Option<unsafe extern "C" fn(*mut c_void, *mut u32) -> i32>,
    presented: Option<unsafe extern "C" fn(*mut c_void, *mut u32, *mut i64) -> i32>,
    wait_frame: Option<unsafe extern "C" fn(*mut c_void, u32) -> i32>,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
}

/// `rdx_presenter_windows_events` of the header.
#[repr(C)]
// The fields are read by the library, not by Rust.
#[allow(dead_code)]
struct Events {
    struct_size: u32,
    context: *mut c_void,
    picture_size: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    device_lost: Option<unsafe extern "C" fn(*mut c_void)>,
}

/// `rdx_presenter_windows_stats` of the header.
#[repr(C)]
#[derive(Clone, Copy, Default)]
// The shell reads some of the counts; the layout is the header's.
#[allow(dead_code)]
struct RawStats {
    struct_size: u32,
    shown: i32,
    decoded: u64,
    presented: u64,
    decode_errors: u64,
    key_requests: u64,
    decode_fault_onset_us: i64,
}

const OK: i32 = 0;

extern "C" {
    fn rdx_presenter_windows_window_display(
        window: *mut c_void,
        composition_device: *mut c_void,
        visual: *mut c_void,
        now_us: extern "C" fn() -> i64,
        out_display: *mut Display,
    ) -> i32;
    fn rdx_presenter_windows_create(
        display: *const Display,
        now_us: extern "C" fn() -> i64,
        events: *const Events,
        out_presenter: *mut *mut Raw,
    ) -> i32;
    fn rdx_presenter_windows_frame_sink(presenter: *mut Raw, out_frame_sink: *mut RdxFrameSink);
    fn rdx_presenter_windows_close(presenter: *mut Raw);
    fn rdx_presenter_windows_destroy(presenter: *mut Raw);
    fn rdx_presenter_windows_read_stats(presenter: *mut Raw, out_stats: *mut RawStats) -> i32;
    fn rdx_presenter_windows_display_changed(presenter: *mut Raw, moved: i32);
    fn rdx_presenter_windows_display_lost(presenter: *mut Raw);
}

/// The core's clock, which the presenter stamps with.
extern "C" fn clock() -> i64 {
    now_us()
}

unsafe extern "C" fn picture_size(context: *mut c_void, width: u32, height: u32) {
    // SAFETY: the context is the inbox the shell keeps until after the presenter is freed.
    let inbox = unsafe { &*context.cast::<Inbox>() };
    inbox.push(Event::PictureSize(Size { width, height }));
}

unsafe extern "C" fn device_lost(context: *mut c_void) {
    // SAFETY: as in `picture_size`.
    let inbox = unsafe { &*context.cast::<Inbox>() };
    inbox.push(Event::DeviceLost);
}

/// What the shell reads of the presenter's counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub is_shown: bool,
    pub decoded: u64,
    pub presented: u64,
}

/// Why no presenter could be made: the step, and the library's status.
#[derive(Clone, Copy, Debug)]
pub struct Refused {
    pub step: &'static str,
    pub status: i32,
}

/// One presenter, for one session. A plain handle: whoever takes it out of the shell's
/// state closes and frees it, in the order `lifecycle::teardown` gives.
#[derive(Clone, Copy)]
pub struct Presenter {
    raw: *mut Raw,
}

impl Presenter {
    /// Makes the window's display and the presenter on it, in that order and on the clock
    /// the core stamps with. `inbox` must outlive the presenter. Window thread.
    pub fn open(hwnd: HWND, tree: &Tree, inbox: &Inbox) -> Result<Presenter, Refused> {
        // SAFETY: all-zero is a valid value of the struct: null pointers and no functions.
        let mut display: Display = unsafe { std::mem::zeroed() };
        // SAFETY: the window and the two composition objects are live and of this thread,
        // and `display` is a struct of the header's layout for the library to fill.
        let status = unsafe {
            rdx_presenter_windows_window_display(
                hwnd.0,
                tree.device_pointer(),
                tree.video_pointer(),
                clock,
                &mut display,
            )
        };
        if status != OK {
            return Err(Refused {
                step: "display",
                status,
            });
        }
        let events = Events {
            struct_size: std::mem::size_of::<Events>() as u32,
            context: std::ptr::from_ref(inbox).cast_mut().cast(),
            picture_size: Some(picture_size),
            device_lost: Some(device_lost),
        };
        let mut raw = null_mut();
        // SAFETY: the display is the one the library just filled, and the library copies it
        // and the events. A display it accepts is released by it when it fails.
        let status = unsafe { rdx_presenter_windows_create(&display, clock, &events, &mut raw) };
        if status != OK || raw.is_null() {
            return Err(Refused {
                step: "create",
                status,
            });
        }
        Ok(Presenter { raw })
    }

    /// What `rdx_viewer_session_attach_frame_sink` takes.
    pub fn sink(self) -> RdxFrameSink {
        // SAFETY: all-zero is a valid value of the struct: null pointers and no functions.
        let mut sink: RdxFrameSink = unsafe { std::mem::zeroed() };
        // SAFETY: a live presenter, and a struct of the header's layout for it to fill.
        unsafe { rdx_presenter_windows_frame_sink(self.raw, &mut sink) };
        sink
    }

    /// Any thread.
    pub fn stats(self) -> Stats {
        let mut stats = RawStats {
            struct_size: std::mem::size_of::<RawStats>() as u32,
            ..RawStats::default()
        };
        // SAFETY: a live presenter, and a struct that says its own size.
        let status = unsafe { rdx_presenter_windows_read_stats(self.raw, &mut stats) };
        if status != OK {
            return Stats::default();
        }
        Stats {
            is_shown: stats.shown != 0,
            decoded: stats.decoded,
            presented: stats.presented,
        }
    }

    pub fn display_changed(self, is_moved: bool) {
        // SAFETY: a live presenter, on the window's thread.
        unsafe { rdx_presenter_windows_display_changed(self.raw, i32::from(is_moved)) };
    }

    pub fn display_lost(self) {
        // SAFETY: a live presenter, on the window's thread.
        unsafe { rdx_presenter_windows_display_lost(self.raw) };
    }

    /// Waits for the library's threads, for up to about four seconds.
    pub fn close(self) {
        // SAFETY: a live presenter, on the window's thread.
        unsafe { rdx_presenter_windows_close(self.raw) };
    }

    /// The last call: the handle and every copy of it are dead afterwards. The sink must be
    /// detached by now.
    pub fn destroy(self) {
        // SAFETY: a presenter that was closed and whose sink is detached, freed once: the
        // shell takes the handle out of its state before it gets here.
        unsafe { rdx_presenter_windows_destroy(self.raw) };
    }
}
