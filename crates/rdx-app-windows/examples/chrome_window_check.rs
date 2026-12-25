//! A real-window check of the session chrome, for a person or a script with a desktop that is
//! shown: it opens the session window as the executable does (the same code: the modules are
//! included from `src/`), with no session in it, so that its pill and the card that says it is
//! connecting stand over the empty picture. A client thread reads the window's tree as a
//! screen reader does, reads and saves the pixels the screen shows of the window, drives the
//! pill through UI Automation (opening and closing a popover, and the card's Cancel, which
//! closes the window), and writes what it saw to the file named on the command line, with
//! the screenshots beside it. It ends by itself, at the latest after 45 seconds.
//!
//! `chrome_window_check <report>`; the exit status is 0 when every check passed. On a desktop
//! that is locked or disconnected the screen shows nothing of the window, and the report
//! says so (`screen=unreadable`) while the checks of the tree still run.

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
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use rdx_app_windows::kit::win::enable_per_monitor_dpi;
    use rdx_viewer_core::facade::CursorMode;
    use windows::core::{Interface, Result};
    use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
        DIB_RGB_COLORS, HGDIOBJ, SRCCOPY,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
        TreeScope_Descendants, UIA_InvokePatternId, UIA_NamePropertyId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetClientRect, PostMessageW, WM_CLOSE,
    };

    use crate::window::win::run_messages;
    use crate::window::win::shell::{Options, Shell, CLASS};

    const WATCHDOG: Duration = Duration::from_secs(45);
    /// The colour the window shows where nothing is drawn, `#0B0C0E`.
    const BACKGROUND: (u8, u8, u8) = (0x0B, 0x0C, 0x0E);

    /// Lines of the report, written from two threads.
    #[derive(Clone, Default)]
    struct Report(Arc<Mutex<Vec<String>>>);

    impl Report {
        fn note(&self, line: impl Into<String>) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line.into());
        }

        fn check(&self, name: &str, ok: bool, detail: impl std::fmt::Display) {
            self.note(format!(
                "{} {name} ({detail})",
                if ok { "ok  " } else { "FAIL" }
            ));
        }

        fn text(&self) -> String {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .join("\n")
                + "\n"
        }

        fn is_good(&self) -> bool {
            !self
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|line| line.starts_with("FAIL"))
        }
    }

    fn write(path: &Path, text: &str) -> bool {
        let pending = path.with_extension("part");
        std::fs::write(&pending, text)
            .and_then(|()| std::fs::rename(&pending, path))
            .is_ok()
    }

    // What the screen shows.

    /// The pixels of the window's client area as the screen shows them: BGRA, rows from the
    /// top.
    struct Screen {
        width: usize,
        height: usize,
        bytes: Vec<u8>,
        origin: (i32, i32),
    }

    impl Screen {
        fn colour(&self, x: i32, y: i32) -> Option<(u8, u8, u8)> {
            let (x, y) = (
                usize::try_from(x - self.origin.0).ok()?,
                usize::try_from(y - self.origin.1).ok()?,
            );
            let at = (y.checked_mul(self.width)?.checked_add(x)?).checked_mul(4)?;
            let pixel = self.bytes.get(at..at + 3)?;
            Some((pixel[2], pixel[1], pixel[0]))
        }
    }

    fn capture(window: HWND) -> Option<Screen> {
        let mut client = RECT::default();
        let mut origin = windows::Win32::Foundation::POINT::default();
        // SAFETY: plain queries and a copy of the screen into a bitmap made here; every
        // object made is given back.
        unsafe {
            GetClientRect(window, &mut client).ok()?;
            if !windows::Win32::Graphics::Gdi::ClientToScreen(window, &mut origin).as_bool() {
                return None;
            }
            let (width, height) = (client.right - client.left, client.bottom - client.top);
            if width <= 0 || height <= 0 {
                return None;
            }
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            let previous = SelectObject(memory, HGDIOBJ(bitmap.0));
            let copied = BitBlt(
                memory,
                0,
                0,
                width,
                height,
                Some(screen),
                origin.x,
                origin.y,
                SRCCOPY | CAPTUREBLT,
            );
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bytes = vec![0u8; width as usize * height as usize * 4];
            let rows = GetDIBits(
                memory,
                bitmap,
                0,
                height as u32,
                Some(bytes.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            SelectObject(memory, previous);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
            (copied.is_ok() && rows != 0).then_some(Screen {
                width: width as usize,
                height: height as usize,
                bytes,
                origin: (origin.x, origin.y),
            })
        }
    }

    /// A PNG with no compression, which every viewer reads and which needs no encoder.
    fn write_png(path: &Path, screen: &Screen) -> bool {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            out.extend_from_slice(&body);
            out.extend_from_slice(&crc32(&body).to_be_bytes());
        }
        let mut raw = Vec::with_capacity((screen.width * 3 + 1) * screen.height);
        for row in 0..screen.height {
            raw.push(0);
            for column in 0..screen.width {
                let at = (row * screen.width + column) * 4;
                raw.extend_from_slice(&[
                    screen.bytes[at + 2],
                    screen.bytes[at + 1],
                    screen.bytes[at],
                ]);
            }
        }
        let mut zlib = vec![0x78, 0x01];
        let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
        for (index, block) in blocks.iter().enumerate() {
            zlib.push(u8::from(index + 1 == blocks.len()));
            zlib.extend_from_slice(&(block.len() as u16).to_le_bytes());
            zlib.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
            zlib.extend_from_slice(block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for byte in &raw {
            a = (a + u32::from(*byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let mut header = Vec::new();
        header.extend_from_slice(&(screen.width as u32).to_be_bytes());
        header.extend_from_slice(&(screen.height as u32).to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        chunk(&mut out, b"IHDR", &header);
        chunk(&mut out, b"IDAT", &zlib);
        chunk(&mut out, b"IEND", &[]);
        std::fs::write(path, out).is_ok()
    }

    // What a screen reader sees.

    struct Seen {
        name: String,
        bounds: RECT,
    }

    unsafe fn tree(automation: &IUIAutomation, window: HWND) -> Result<Vec<Seen>> {
        // SAFETY: the caller's contract: live COM interfaces of this client.
        unsafe {
            let root = automation.ElementFromHandle(window)?;
            let all = root.FindAll(TreeScope_Descendants, &automation.CreateTrueCondition()?)?;
            let mut seen = Vec::new();
            for index in 0..all.Length()? {
                let element = all.GetElement(index)?;
                seen.push(Seen {
                    name: element.CurrentName()?.to_string(),
                    bounds: element.CurrentBoundingRectangle()?,
                });
            }
            Ok(seen)
        }
    }

    unsafe fn find(
        automation: &IUIAutomation,
        window: HWND,
        name: &str,
    ) -> Result<IUIAutomationElement> {
        // SAFETY: the caller's contract: live COM interfaces of this client.
        unsafe {
            let root = automation.ElementFromHandle(window)?;
            let condition =
                automation.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(name))?;
            root.FindFirst(TreeScope_Descendants, &condition)
        }
    }

    unsafe fn invoke(automation: &IUIAutomation, window: HWND, name: &str) -> Result<()> {
        // SAFETY: the caller's contract: live COM interfaces of this client.
        unsafe {
            find(automation, window, name)?
                .GetCurrentPattern(UIA_InvokePatternId)?
                .cast::<IUIAutomationInvokePattern>()?
                .Invoke()
        }
    }

    fn pause() {
        std::thread::sleep(Duration::from_millis(500));
    }

    fn is_drawn(screen: &Screen, bounds: RECT) -> Option<bool> {
        let colour = screen.colour(
            (bounds.left + bounds.right) / 2,
            (bounds.top + bounds.bottom) / 2,
        )?;
        Some(colour != BACKGROUND)
    }

    fn client(window: isize, path: PathBuf, report: Report) {
        let window = HWND(window as *mut _);
        pause();
        let outcome = (|| -> Result<()> {
            // SAFETY: COM calls on interfaces this thread made, with values that live for
            // each call.
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                let seen = tree(&automation, window)?;
                let names: Vec<&str> = seen.iter().map(|s| s.name.as_str()).collect();
                report.note(format!("tree: {names:?}"));
                for expected in [
                    "Remote desktop of Chrome check",
                    "Session controls",
                    "Connection path",
                    "Quality",
                    "Keyboard",
                    "Fullscreen, off",
                    "Disconnect",
                    "Session status",
                    "Connecting to Chrome check…",
                    "Cancel",
                ] {
                    report.check(
                        &format!("the tree has {expected}"),
                        names.contains(&expected),
                        "",
                    );
                }
                screens(&automation, window, &seen, &path, &report)?;
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            report.check("the client ran", false, error);
        }
        // SAFETY: posting returns at once, and a window that is gone refuses.
        let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }

    unsafe fn screens(
        automation: &IUIAutomation,
        window: HWND,
        seen: &[Seen],
        path: &Path,
        report: &Report,
    ) -> Result<()> {
        let bounds = |name: &str| seen.iter().find(|s| s.name == name).map(|s| s.bounds);
        let first = capture(window);
        match &first {
            None => report.note("screen=unreadable"),
            Some(screen) => {
                let _ = write_png(&path.with_extension("1.png"), screen);
                for part in ["Session controls", "Session status"] {
                    let drawn = bounds(part).and_then(|rect| is_drawn(screen, rect));
                    report.check(
                        &format!("{part} is on the screen"),
                        drawn == Some(true),
                        format!("{drawn:?}"),
                    );
                }
            }
        }
        // SAFETY: the caller's contract: live COM interfaces of this client.
        unsafe { invoke(automation, window, "Quality")? };
        pause();
        let opened = tree(automation, window)?;
        report.check(
            "invoking Quality opens its popover",
            opened.iter().any(|s| s.name == "Options"),
            "",
        );
        if let (Some(screen), Some(rect)) = (
            capture(window),
            opened
                .iter()
                .find(|s| s.name == "Options")
                .map(|s| s.bounds),
        ) {
            let _ = write_png(&path.with_extension("2.png"), &screen);
            report.check(
                "the popover is on the screen",
                is_drawn(&screen, rect) == Some(true),
                "",
            );
        }
        // SAFETY: the caller's contract: live COM interfaces of this client.
        unsafe { invoke(automation, window, "Quality")? };
        pause();
        let closed = tree(automation, window)?;
        report.check(
            "invoking it again closes it",
            !closed.iter().any(|s| s.name == "Options"),
            "",
        );
        // SAFETY: the caller's contract: live COM interfaces of this client.
        unsafe { invoke(automation, window, "Cancel")? };
        pause();
        Ok(())
    }

    pub fn run() -> ExitCode {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let [report_path] = arguments.as_slice() else {
            eprintln!("usage: chrome_window_check <report>");
            return ExitCode::from(2);
        };
        let path = PathBuf::from(report_path);
        let report = Report::default();
        let watched = (path.clone(), report.clone());
        std::thread::spawn(move || {
            std::thread::sleep(WATCHDOG);
            watched.1.note("FAIL watchdog (the window did not close)");
            write(&watched.0, &watched.1.text());
            std::process::exit(3);
        });
        enable_per_monitor_dpi();
        // SAFETY: initialises COM for this thread, which becomes the window's.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let opened = Shell::open(Options {
            name: "Chrome check".to_owned(),
            title: rdx_viewer_core::facade::window_title("Chrome check".to_owned()),
            content: (900, 560),
            has_system_shortcuts: false,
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
        let _shell = match opened {
            Ok(shell) => shell,
            Err(error) => {
                report.check("the window opened", false, error);
                write(&path, &report.text());
                return ExitCode::FAILURE;
            }
        };
        // SAFETY: looks this thread's own window up by its class.
        let window = unsafe { FindWindowW(CLASS, None) }.map_or(0, |window| window.0 as isize);
        report.check("the window was found", window != 0, "");
        let helper = {
            let (path, report) = (path.clone(), report.clone());
            std::thread::spawn(move || client(window, path, report))
        };
        run_messages();
        let _ = helper.join();
        crate::window::win::shell::forget();
        report.note("closed=true");
        if write(&path, &report.text()) && report.is_good() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}
