//! A real-window check of the session window, for a person or a script with a desktop: it
//! opens the session window as the executable does (the same code: the modules are included
//! from `src/`), with its composition tree, its presenter and its raw keyboard input, and
//! hands the presenter encoded frames the way a session's receive thread would, from another
//! thread. No session, no network. It turns fullscreen on and off through the window's own
//! command, reads the screen at the middle of the window before the first frame and with the
//! frames shown, closes the window through its own close and writes what it saw to a file.
//! It ends by itself, at the latest after 50 seconds.
//!
//! `session_window_check <frames> <result>`; `<frames>` is a directory written by
//! `node native/presenter/windows/test-presenter.mjs window-test`. The exit status is 0 when
//! frames were decoded and the picture was placed. On a desktop that is locked or
//! disconnected no frame reaches the screen, and the result says so (`presented=0`).

#[cfg(not(windows))]
fn main() {
    eprintln!("This example runs on Windows only.");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    check::run()
}

// The executable's own modules. What only the executable's entry uses is unused here.
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/chrome/mod.rs"]
mod chrome;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/input/mod.rs"]
mod input;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/window/mod.rs"]
mod window;

#[cfg(windows)]
mod check {
    use std::ffi::c_void;
    use std::path::Path;
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::time::Duration;

    use rdx_app_windows::kit::win::enable_per_monitor_dpi;
    use rdx_viewer_core::facade::CursorMode;
    use rdx_viewer_core::frame_sink::{
        now_us, RdxFrame, RdxFrameReports, RdxFrameSink, RDX_FRAME_KEY,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{ClientToScreen, GetDC, GetPixel, ReleaseDC, CLR_INVALID};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetClientRect, PostMessageW, WM_CLOSE, WM_SYSCOMMAND,
    };

    use crate::window::win::run_messages;
    use crate::window::win::shell::{Options, Shell, CLASS};

    /// The window's own fullscreen command (`shell::COMMAND_FULLSCREEN`).
    const COMMAND_FULLSCREEN: usize = 0x0010;
    const FRAMES: usize = 20;
    const WATCHDOG: Duration = Duration::from_secs(50);

    static DECODED: AtomicU32 = AtomicU32::new(0);
    static PRESENTED: AtomicU32 = AtomicU32::new(0);
    static FAILED: AtomicU32 = AtomicU32::new(0);
    static STALLED: AtomicU32 = AtomicU32::new(0);
    static KEY_REQUESTS: AtomicU32 = AtomicU32::new(0);
    static WIDTH: AtomicU32 = AtomicU32::new(0);
    static HEIGHT: AtomicU32 = AtomicU32::new(0);
    static FED: AtomicU64 = AtomicU64::new(0);
    /// What the screen showed at the middle of the window, as a `COLORREF` (blue, green, red):
    /// before the first frame, and with the frames shown.
    static SCREEN_BEFORE: AtomicU32 = AtomicU32::new(CLR_INVALID);
    static SCREEN_SHOWN: AtomicU32 = AtomicU32::new(CLR_INVALID);

    unsafe extern "C" fn decoded(_: *mut c_void, _: u32, _: i64, _: i32, width: u32, height: u32) {
        WIDTH.store(width, Ordering::SeqCst);
        HEIGHT.store(height, Ordering::SeqCst);
        DECODED.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn presented(_: *mut c_void, _: u32, _: i64, _: i64) {
        PRESENTED.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn decode_failed(_: *mut c_void, _: u32) {
        FAILED.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn decode_stalled(_: *mut c_void) {
        STALLED.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn request_keyframe(_: *mut c_void, _: u32, _: u32) {
        KEY_REQUESTS.fetch_add(1, Ordering::SeqCst);
    }

    /// The frames of a directory, in the order its manifest names them.
    fn load_frames(directory: &Path) -> Vec<Vec<u8>> {
        let manifest = std::fs::read_to_string(directory.join("manifest.json")).unwrap_or_default();
        manifest
            .split("\"file\": \"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .filter_map(|name| std::fs::read(directory.join(name)).ok())
            .collect()
    }

    /// A presenter's sink, for the one thread that hands it frames.
    struct Feed(RdxFrameSink);
    // SAFETY: the sink's functions are for the thread that hands the presenter its frames,
    // one call at a time, which is the one thread this value is moved to.
    unsafe impl Send for Feed {}

    fn post(window: isize, message: u32, wparam: usize) {
        // SAFETY: posting returns at once, and a window that is gone refuses.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(window as *mut _)),
                message,
                WPARAM(wparam),
                LPARAM(0),
            )
        };
    }

    /// What a session's receive thread does with a sink, over one attempt of `frames`; then
    /// the window is asked to close, as its close button asks.
    fn feed(feed: Feed, frames: Vec<Vec<u8>>, window: isize) {
        let Feed(sink) = feed;
        // The presenter reports on its own threads until the window's thread closed it, which
        // may be after this function returned: the reports live for the process.
        let reports: &'static RdxFrameReports = Box::leak(Box::new(RdxFrameReports {
            struct_size: std::mem::size_of::<RdxFrameReports>() as u32,
            context: std::ptr::null_mut(),
            decoded: Some(decoded),
            presented: Some(presented),
            decode_failed: Some(decode_failed),
            decode_stalled: Some(decode_stalled),
            request_keyframe: Some(request_keyframe),
            display_refresh_hz: None,
        }));
        std::thread::sleep(Duration::from_millis(300));
        SCREEN_BEFORE.store(middle_on_screen(window), Ordering::SeqCst);
        post(window, WM_SYSCOMMAND, COMMAND_FULLSCREEN);
        // SAFETY: the sink is a live presenter's until the window closes, which this thread
        // asks for only after its last call into the sink; each frame's bytes live for its
        // call, and an all-zero frame is a valid one to fill.
        unsafe {
            if let Some(attached) = sink.attached {
                attached(sink.sink, reports);
            }
            if let Some(began) = sink.attempt_began {
                began(sink.sink, 1);
            }
            if let Some(presenting) = sink.attempt_presenting {
                presenting(sink.sink, 1);
            }
            for (index, unit) in frames.iter().take(FRAMES).enumerate() {
                let now = now_us();
                let mut frame: RdxFrame = std::mem::zeroed();
                frame.struct_size = std::mem::size_of::<RdxFrame>() as u32;
                frame.frame_id = index as u32 + 1;
                frame.flags = if index == 0 { RDX_FRAME_KEY } else { 0 };
                frame.data = unit.as_ptr();
                frame.length = unit.len();
                frame.recv_first_us = now;
                frame.recv_last_us = now;
                frame.complete_us = now;
                if let Some(hand) = sink.frame {
                    hand(sink.sink, &frame);
                    FED.fetch_add(1, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(16));
                if index == FRAMES / 2 {
                    post(window, WM_SYSCOMMAND, COMMAND_FULLSCREEN);
                }
            }
            std::thread::sleep(Duration::from_millis(1500));
            SCREEN_SHOWN.store(middle_on_screen(window), Ordering::SeqCst);
            if let Some(ended) = sink.attempt_ended {
                ended(sink.sink, 1, 2);
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        post(window, WM_CLOSE, 0);
    }

    /// The colour the screen shows at the middle of the window, or `CLR_INVALID` when the
    /// screen cannot be read.
    fn middle_on_screen(window: isize) -> u32 {
        let window = HWND(window as *mut _);
        let mut client = RECT::default();
        // SAFETY: plain queries with values that live for the calls; the screen's device
        // context is given back here.
        unsafe {
            if GetClientRect(window, &mut client).is_err() {
                return CLR_INVALID;
            }
            let mut middle = POINT {
                x: client.right / 2,
                y: client.bottom / 2,
            };
            if !ClientToScreen(window, &mut middle).as_bool() {
                return CLR_INVALID;
            }
            let screen = GetDC(None);
            let colour = GetPixel(screen, middle.x, middle.y);
            ReleaseDC(None, screen);
            colour.0
        }
    }

    fn write(result: &str, text: &str) -> bool {
        let pending = format!("{result}.part");
        std::fs::write(&pending, text)
            .and_then(|()| std::fs::rename(&pending, result))
            .is_ok()
    }

    fn counts() -> String {
        format!(
            "fed={} decoded={} presented={} decode_failed={} stalled={} key_requests={} picture={}x{} screen_before={:06x} screen_shown={:06x}",
            FED.load(Ordering::SeqCst),
            DECODED.load(Ordering::SeqCst),
            PRESENTED.load(Ordering::SeqCst),
            FAILED.load(Ordering::SeqCst),
            STALLED.load(Ordering::SeqCst),
            KEY_REQUESTS.load(Ordering::SeqCst),
            WIDTH.load(Ordering::SeqCst),
            HEIGHT.load(Ordering::SeqCst),
            SCREEN_BEFORE.load(Ordering::SeqCst),
            SCREEN_SHOWN.load(Ordering::SeqCst),
        )
    }

    pub fn run() -> ExitCode {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let [frames, result] = arguments.as_slice() else {
            eprintln!("usage: session_window_check <frames> <result>");
            return ExitCode::from(2);
        };
        let watched = result.clone();
        std::thread::spawn(move || {
            std::thread::sleep(WATCHDOG);
            write(&watched, &format!("error=watchdog\n{}\n", counts()));
            std::process::exit(3);
        });
        let frames = load_frames(Path::new(frames));
        if frames.len() < FRAMES {
            write(result, "error=no frames\n");
            return ExitCode::from(2);
        }
        enable_per_monitor_dpi();
        // SAFETY: initialises COM for this thread, which becomes the window's.
        let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let opened = Shell::open(Options {
            name: "Window check".to_owned(),
            title: rdx_viewer_core::facade::window_title("Window check".to_owned()),
            content: (640, 400),
            has_system_shortcuts: true,
            is_opening_fullscreen: false,
            cursor_mode: CursorMode::Local,
            is_modifier_swap_on: false,
            is_media_inside_tailscale: false,
            is_showing_statistics: false,
            pill_anchor: 0.5,
            frame_rate_cap: 0,
            codec: None,
            settings_root: None,
            has_clipboard_service: false,
            at: None,
            ties: Default::default(),
            hooks: None,
        });
        let shell = match opened {
            Ok(shell) => shell,
            Err(error) => {
                write(result, &format!("com_ok={}\nerror={error}\n", com.is_ok()));
                return ExitCode::FAILURE;
            }
        };
        // SAFETY: looks this thread's own window up by its class.
        let window = unsafe { FindWindowW(CLASS, None) }.map_or(0, |window| window.0 as isize);
        let before = shell.stats();
        let feeder = shell
            .sink()
            .map(Feed)
            .map(|sink| std::thread::spawn(move || feed(sink, frames, window)));
        run_messages();
        let is_fed = feeder.is_some_and(|feeder| feeder.join().is_ok());
        let placement = shell.placement();
        crate::window::win::shell::forget();
        let text = format!(
            "opened=true window_found={} fed_to_end={is_fed}\nbefore: {before:?}\n{}\nplacement={placement:?}\nclosed=true\n",
            window != 0,
            counts(),
        );
        let is_good = is_fed
            && DECODED.load(Ordering::SeqCst) as usize == FRAMES
            && FAILED.load(Ordering::SeqCst) == 0
            && placement.is_some();
        if write(result, &text) && is_good {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}
