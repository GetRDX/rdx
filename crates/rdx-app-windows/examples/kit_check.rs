//! A real-window check of the Windows kit, for a person or a script with a desktop: it opens
//! one window showing each control, starts a second copy of itself as a UI Automation client
//! (a separate process, as a screen reader is), which walks the window's tree, drives every
//! control through its automation pattern and through posted pointer and key messages and
//! listens for the events the kit raises, and writes what both processes saw to the file
//! named on the command line. It closes itself when done and at the latest after 55 seconds.
//!
//! `kit_check <report-file>`; the exit status is 0 when every check passed. (The client
//! copy is started as `kit_check --client <window> <file>`.)

#[cfg(not(windows))]
fn main() {
    eprintln!("This example runs on Windows only.");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    app::run()
}

#[cfg(windows)]
mod app {
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode};
    use std::rc::Rc;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use rdx_app_windows::kit::win::{enable_per_monitor_dpi, Host, Painter};
    use rdx_app_windows::kit::{
        ButtonSpec, Content, ControlId, ElementRef, KitEvent, Rect, Shape, SliderRange, SliderSpec,
        ToggleRole, ToggleSpec, Tone, Variant,
    };
    use windows::core::{implement, w, Interface, Ref, Result};
    use windows::Win32::Foundation::{E_FAIL, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_ALPHA_MODE_UNKNOWN, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1RenderTarget,
        D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
        D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
        D2D1_RENDER_TARGET_USAGE_NONE,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
    use windows::Win32::Graphics::Gdi::{ScreenToClient, ValidateRect};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        COINIT_MULTITHREADED, SAFEARRAY,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Ole::{
        SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
        IUIAutomationEventHandler, IUIAutomationEventHandler_Impl,
        IUIAutomationFocusChangedEventHandler, IUIAutomationFocusChangedEventHandler_Impl,
        IUIAutomationInvokePattern, IUIAutomationPropertyChangedEventHandler,
        IUIAutomationPropertyChangedEventHandler_Impl, IUIAutomationRangeValuePattern,
        IUIAutomationStructureChangedEventHandler, IUIAutomationStructureChangedEventHandler_Impl,
        IUIAutomationTogglePattern, IUIAutomationTreeWalker, StructureChangeType, ToggleState_On,
        TreeScope_Subtree, UIA_InvokePatternId, UIA_Invoke_InvokedEventId, UIA_NamePropertyId,
        UIA_RangeValuePatternId, UIA_RangeValueValuePropertyId, UIA_TogglePatternId,
        UIA_ToggleToggleStatePropertyId, UIA_WindowControlTypeId, UIA_EVENT_ID, UIA_PATTERN_ID,
        UIA_PROPERTY_ID,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_TAB;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetForegroundWindow, GetMessageW, LoadCursorW, PostMessageW, PostQuitMessage,
        RegisterClassExW, SetForegroundWindow, SetTimer, ShowWindow, TranslateMessage, CS_HREDRAW,
        CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW, MSG, SW_SHOW, WINDOW_EX_STYLE, WM_APP, WM_CLOSE,
        WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_PAINT,
        WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
    };

    const WATCHDOG_MS: u32 = 55_000;

    /// Posted by the client to mark a place in the window's own log.
    const WM_MARKER: u32 = WM_APP + 0x60;
    /// Posted by the client: add, and remove, a control while it listens.
    const WM_ADD_TEMP: u32 = WM_APP + 0x61;
    const WM_REMOVE_TEMP: u32 = WM_APP + 0x62;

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

        fn lines(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        fn contains(&self, needle: &str) -> bool {
            self.lines().iter().any(|l| l.contains(needle))
        }
    }

    struct Window {
        host: Host,
        painter: Painter,
        factory: ID2D1Factory,
        target: RefCell<Option<ID2D1HwndRenderTarget>>,
        report: Report,
        output: PathBuf,
        last_focus: RefCell<String>,
        temp: Cell<Option<ControlId>>,
    }

    thread_local! {
        static WINDOW: RefCell<Option<Rc<Window>>> = const { RefCell::new(None) };
    }

    impl Window {
        fn target(&self, hwnd: HWND) -> Result<ID2D1RenderTarget> {
            if self.target.borrow().is_none() {
                let mut client = windows::Win32::Foundation::RECT::default();
                // SAFETY: `client` is a live local and `hwnd` is this window.
                unsafe { GetClientRect(hwnd, &mut client)? };
                let properties = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_UNKNOWN,
                        alphaMode: D2D1_ALPHA_MODE_UNKNOWN,
                    },
                    // Drawing is in pixels: the kit has already applied the window's scale.
                    dpiX: 96.0,
                    dpiY: 96.0,
                    usage: D2D1_RENDER_TARGET_USAGE_NONE,
                    minLevel: Default::default(),
                };
                let window = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                    hwnd,
                    pixelSize: D2D_SIZE_U {
                        width: (client.right - client.left).max(1) as u32,
                        height: (client.bottom - client.top).max(1) as u32,
                    },
                    presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                };
                // SAFETY: both property structs are live locals.
                let made = unsafe { self.factory.CreateHwndRenderTarget(&properties, &window)? };
                *self.target.borrow_mut() = Some(made);
            }
            let target = self.target.borrow();
            target.as_ref().expect("just made").cast()
        }

        fn paint(&self, hwnd: HWND) {
            let result = (|| -> Result<()> {
                let target = self.target(hwnd)?;
                let surface = self.host.view(|kit| kit.theme().palette.surface);
                let clear = D2D1_COLOR_F {
                    r: f32::from(surface.r) / 255.0,
                    g: f32::from(surface.g) / 255.0,
                    b: f32::from(surface.b) / 255.0,
                    a: 1.0,
                };
                // SAFETY: a begin, clear, paint and end on a live target of this window.
                unsafe {
                    target.BeginDraw();
                    target.Clear(Some(&clear));
                    let painted = self.host.paint(&self.painter, &target);
                    target.EndDraw(None, None)?;
                    painted
                }
            })();
            if let Err(error) = result {
                self.report.note(format!("FAIL paint ({error})"));
                *self.target.borrow_mut() = None;
            }
            // SAFETY: tells Windows the whole window is painted.
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
        }

        fn resize(&self, hwnd: HWND) {
            let mut client = windows::Win32::Foundation::RECT::default();
            // SAFETY: `client` is a live local and `hwnd` is this window.
            if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
                return;
            }
            if let Some(target) = self.target.borrow().as_ref() {
                let size = D2D_SIZE_U {
                    width: (client.right - client.left).max(1) as u32,
                    height: (client.bottom - client.top).max(1) as u32,
                };
                // SAFETY: the size is a live local.
                if let Err(error) = unsafe { target.Resize(&size) } {
                    self.report.note(format!("FAIL resize ({error})"));
                }
            }
        }

        fn record(&self, events: &[KitEvent]) {
            for event in events {
                self.report.note(format!("app event: {event:?}"));
            }
        }

        /// Notes where the kit's keyboard focus is whenever it has moved.
        fn note_focus(&self) {
            let name = self.host.view(|kit| {
                let snapshot = kit.snapshot();
                kit.focus()
                    .and_then(|id| {
                        snapshot
                            .get(ElementRef::control(id))
                            .map(|e| e.name.clone())
                    })
                    .unwrap_or_default()
            });
            if *self.last_focus.borrow() != name {
                self.report.note(format!("app focus: {name}"));
                *self.last_focus.borrow_mut() = name;
            }
        }

        /// Checks that need the window's own log: what reached the application, and the
        /// order the keyboard moved the focus in between the client's markers.
        fn check_own_log(&self) {
            let lines = self.report.lines();
            let seen = |needle: &str| {
                lines
                    .iter()
                    .any(|l| l.starts_with("app event") && l.contains(needle))
            };
            for (what, needle) in [
                ("Invoke", "Invoked"),
                ("Toggle", "Toggled(true)"),
                ("SetValue", "ValueChanged(80.0)"),
            ] {
                self.report.check(
                    &format!("{what} reaches the application"),
                    seen(needle),
                    needle,
                );
            }
            let marker = |n: usize| lines.iter().position(|l| *l == format!("marker {n}"));
            let (Some(start), Some(end), Some(clicked)) = (marker(1), marker(2), marker(3)) else {
                self.report
                    .note("FAIL the client's markers did not all arrive");
                return;
            };
            let order: Vec<&str> = lines[start + 1..end]
                .iter()
                .filter_map(|l| l.strip_prefix("app focus: "))
                .collect();
            let expected = ["Connect", "Swap", "Show statistics", "Volume", "Connect"];
            self.report.check(
                "Tab walks every control in order and round",
                order == expected,
                format!("{order:?}"),
            );
            let pointer = lines[end..clicked]
                .iter()
                .any(|l| l.starts_with("app event") && l.contains("Toggled(true)"));
            self.report.check(
                "a posted click toggles through the pointer path",
                pointer,
                "",
            );
        }

        fn finish(&self) {
            self.host.disconnect();
            self.check_own_log();
            let lines = self.report.lines();
            let failures = lines.iter().filter(|l| l.starts_with("FAIL")).count();
            let passes = lines.iter().filter(|l| l.starts_with("ok")).count();
            let mut text = lines.join("\n");
            text.push_str(&format!("\nchecks: {passes} passed, {failures} failed\n"));
            if let Err(error) = std::fs::write(&self.output, text) {
                eprintln!("could not write the report: {error}");
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let window = WINDOW.with(|w| w.borrow().clone());
            if let Some(window) = window {
                match msg {
                    WM_PAINT => {
                        window.paint(hwnd);
                        return Some(LRESULT(0));
                    }
                    WM_ERASEBKGND => return Some(LRESULT(1)),
                    WM_ADD_TEMP => {
                        let spec = ButtonSpec::new(
                            "Temp",
                            Content::Text("Temp".into()),
                            Rect::new(300.0, 16.0, 72.0, 28.0),
                        );
                        let id = window.host.update(|kit| kit.add_button(kit.root(), spec));
                        window.temp.set(id.ok());
                        return Some(LRESULT(0));
                    }
                    WM_REMOVE_TEMP => {
                        if let Some(id) = window.temp.take() {
                            window.host.update(|kit| kit.remove(id)).ok();
                        }
                        return Some(LRESULT(0));
                    }
                    WM_MARKER => {
                        window.report.note(format!("marker {}", wparam.0));
                        return Some(LRESULT(0));
                    }
                    WM_SIZE => window.resize(hwnd),
                    WM_TIMER => {
                        window
                            .report
                            .note("FAIL watchdog (the check did not finish in time)");
                        // SAFETY: closes this window from its own thread.
                        let _ = unsafe { DestroyWindow(hwnd) };
                        return Some(LRESULT(0));
                    }
                    WM_DESTROY => {
                        window.finish();
                        // SAFETY: ends this thread's message loop.
                        unsafe { PostQuitMessage(0) };
                    }
                    _ => {}
                }
                let handled = window.host.handle_message(msg, wparam, lparam);
                window.record(&handled.events);
                window.note_focus();
                if let Some(error) = window.host.take_notify_error() {
                    window.report.note(format!("FAIL notify ({error})"));
                }
                if let Some(result) = handled.result {
                    return Some(result);
                }
            }
            None
        }));
        match handled {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            Err(_) => std::process::exit(101),
        }
        // SAFETY: the default procedure takes the arguments it was given.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn build(host: &Host) -> Result<()> {
        let height = 28.0;
        host.update(|kit| {
            let root = kit.root();
            let mut connect = ButtonSpec::new(
                "Connect",
                Content::Text("Connect".into()),
                Rect::new(16.0, 16.0, 96.0, height),
            );
            connect.tone = Tone::Accent;
            kit.add_button(root, connect).map_err(rdx_error)?;
            let mut swap = ToggleSpec::new(
                "Swap",
                Content::Text("Swap".into()),
                ToggleRole::Button,
                Rect::new(124.0, 16.0, 72.0, height),
            );
            swap.off_tone = Tone::Subtle;
            swap.shape = Shape::Pill;
            kit.add_toggle(root, swap).map_err(rdx_error)?;
            let stats = ToggleSpec::new(
                "Show statistics",
                Content::Text("Show statistics".into()),
                ToggleRole::CheckBox,
                Rect::new(16.0, 104.0, 200.0, height),
            );
            kit.add_toggle(root, stats).map_err(rdx_error)?;
            let volume = SliderSpec {
                name: "Volume".into(),
                range: SliderRange {
                    min: 0.0,
                    max: 100.0,
                    step: 5.0,
                    large_step: 20.0,
                },
                value: 50.0,
                bounds: Rect::new(16.0, 148.0, 240.0, height),
                enabled: true,
            };
            kit.add_slider(root, volume).map_err(rdx_error)?;
            Ok::<(), windows::core::Error>(())
        })
    }

    fn rdx_error(error: rdx_app_windows::kit::KitError) -> windows::core::Error {
        windows::core::Error::new(windows::Win32::Foundation::E_FAIL, format!("{error:?}"))
    }

    pub fn run() -> ExitCode {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let outcome = match args.as_slice() {
            [flag, window, output] if flag == "--client" => {
                return run_client(&window.to_string_lossy(), Path::new(output));
            }
            [output] => open(PathBuf::from(output)),
            _ => {
                eprintln!("usage: kit_check <report-file>");
                return ExitCode::from(2);
            }
        };
        match outcome {
            Ok(code) => code,
            Err(error) => {
                eprintln!("kit_check failed to start: {error}");
                ExitCode::FAILURE
            }
        }
    }

    /// The client copy: drives the window of the other process and writes what it saw.
    fn run_client(window: &str, output: &Path) -> ExitCode {
        let Ok(handle) = window.parse::<isize>() else {
            eprintln!("the window must be a number");
            return ExitCode::from(2);
        };
        let report = Report::default();
        if let Err(error) = client(handle, &report) {
            report.note(format!("FAIL client ({error})"));
        }
        let failed = report.lines().iter().any(|l| l.starts_with("FAIL"));
        if let Err(error) = std::fs::write(output, report.lines().join("\n")) {
            eprintln!("could not write the client's report: {error}");
            return ExitCode::FAILURE;
        }
        if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }

    fn open(output: PathBuf) -> Result<ExitCode> {
        let report = Report::default();
        report.note(format!(
            "per-monitor DPI set by this run: {}",
            enable_per_monitor_dpi()
        ));
        // SAFETY: initialises COM for this thread, on which the kit's host answers automation.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        // SAFETY: registers a window class of this module and creates one window on this thread.
        let hwnd = unsafe {
            let module = GetModuleHandleW(None)?;
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(window_proc),
                hInstance: module.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: w!("RdxKitCheck"),
                ..Default::default()
            };
            if RegisterClassExW(&class) == 0 {
                return Err(windows::core::Error::from_thread());
            }
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("RdxKitCheck"),
                w!("Kit check"),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                480,
                640,
                None,
                None,
                Some(module.into()),
                None,
            )?
        };
        let host = Host::new(hwnd, Variant::FollowSystem)?;
        build(&host)?;
        // SAFETY: a plain query.
        report.note(format!("window dpi: {}", unsafe { GetDpiForWindow(hwnd) }));
        let window = Rc::new(Window {
            host,
            painter: Painter::new()?,
            // SAFETY: creating a single-threaded factory has no preconditions.
            factory: unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? },
            target: RefCell::new(None),
            report: report.clone(),
            output,
            last_focus: RefCell::new(String::new()),
            temp: Cell::new(None),
        });
        WINDOW.with(|w| *w.borrow_mut() = Some(Rc::clone(&window)));
        // SAFETY: shows and arms the window just created, on its own thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let foreground = SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd;
            report.note(format!("window is foreground: {foreground}"));
            SetTimer(Some(hwnd), 1, WATCHDOG_MS, None);
        }
        let handle = hwnd.0 as isize;
        let client_report = report.clone();
        let executable = std::env::current_exe()
            .map_err(|e| windows::core::Error::new(E_FAIL, e.to_string()))?;
        let client_output = window.output.with_extension("client.txt");
        std::thread::spawn(move || {
            let status = Command::new(executable)
                .arg("--client")
                .arg(handle.to_string())
                .arg(&client_output)
                .status();
            match status {
                Ok(status) => client_report.note(format!("client process exited: {status}")),
                Err(error) => {
                    client_report.note(format!("FAIL the client could not be started ({error})"))
                }
            }
            match std::fs::read_to_string(&client_output) {
                Ok(text) => text.lines().for_each(|line| client_report.note(line)),
                Err(error) => {
                    client_report.note(format!("FAIL the client left no report ({error})"))
                }
            }
            // SAFETY: posting to the window from another thread is allowed.
            let _ = unsafe {
                PostMessageW(Some(HWND(handle as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0))
            };
        });
        let mut message = MSG::default();
        // SAFETY: the usual message loop of the thread that owns the window.
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
            // SAFETY: as above.
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        WINDOW.with(|w| *w.borrow_mut() = None);
        let failed = report.lines().iter().any(|l| l.starts_with("FAIL"));
        Ok(if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        })
    }

    #[implement(IUIAutomationFocusChangedEventHandler)]
    struct FocusLog(Report);

    impl IUIAutomationFocusChangedEventHandler_Impl for FocusLog_Impl {
        fn HandleFocusChangedEvent(&self, sender: Ref<'_, IUIAutomationElement>) -> Result<()> {
            self.0.note(format!(
                "client heard: focus changed to {}",
                name_of(sender.as_ref())
            ));
            Ok(())
        }
    }

    #[implement(IUIAutomationPropertyChangedEventHandler)]
    struct PropertyLog(Report);

    impl IUIAutomationPropertyChangedEventHandler_Impl for PropertyLog_Impl {
        fn HandlePropertyChangedEvent(
            &self,
            sender: Ref<'_, IUIAutomationElement>,
            property: UIA_PROPERTY_ID,
            _new: &VARIANT,
        ) -> Result<()> {
            self.0.note(format!(
                "client heard: property {} changed on {}",
                property.0,
                name_of(sender.as_ref())
            ));
            Ok(())
        }
    }

    #[implement(IUIAutomationEventHandler)]
    struct EventLog(Report);

    impl IUIAutomationEventHandler_Impl for EventLog_Impl {
        fn HandleAutomationEvent(
            &self,
            sender: Ref<'_, IUIAutomationElement>,
            event: UIA_EVENT_ID,
        ) -> Result<()> {
            self.0.note(format!(
                "client heard: event {} on {}",
                event.0,
                name_of(sender.as_ref())
            ));
            Ok(())
        }
    }

    #[implement(IUIAutomationStructureChangedEventHandler)]
    struct StructureLog(Report);

    impl IUIAutomationStructureChangedEventHandler_Impl for StructureLog_Impl {
        fn HandleStructureChangedEvent(
            &self,
            sender: Ref<'_, IUIAutomationElement>,
            change: StructureChangeType,
            runtime_id: *const SAFEARRAY,
        ) -> Result<()> {
            self.0.note(format!(
                "client heard: structure {} sender={} rid={:?}",
                change.0,
                name_of(sender.as_ref()),
                read_ints(runtime_id)
            ));
            Ok(())
        }
    }

    /// The integers of a runtime id; nothing for a null array.
    fn read_ints(array: *const SAFEARRAY) -> Vec<i32> {
        if array.is_null() {
            return Vec::new();
        }
        // SAFETY: the array is a vector of 32-bit integers given by UI Automation, read
        // within its bounds.
        unsafe {
            let (low, high) = (
                SafeArrayGetLBound(array, 1).unwrap_or(0),
                SafeArrayGetUBound(array, 1).unwrap_or(-1),
            );
            (low..=high)
                .filter_map(|at| {
                    let mut value = 0i32;
                    SafeArrayGetElement(array, &at, std::ptr::from_mut(&mut value).cast())
                        .ok()
                        .map(|()| value)
                })
                .collect()
        }
    }

    fn name_of(element: Option<&IUIAutomationElement>) -> String {
        // SAFETY: a property read on a live element of the client.
        element.map_or_else(String::new, |e| {
            unsafe { e.CurrentName() }
                .map(|n| n.to_string())
                .unwrap_or_default()
        })
    }

    fn pause() {
        std::thread::sleep(Duration::from_millis(350));
    }

    /// The patterns an element owes, by the names this check gives them.
    const PATTERNS: [(&str, UIA_PATTERN_ID); 3] = [
        ("invoke", UIA_InvokePatternId),
        ("toggle", UIA_TogglePatternId),
        ("range", UIA_RangeValuePatternId),
    ];

    fn owed_patterns(element: &IUIAutomationElement) -> Vec<&'static str> {
        PATTERNS
            .iter()
            // SAFETY: asks a live element for a pattern; failure means it has none.
            .filter(|(_, id)| unsafe { element.GetCurrentPattern(*id) }.is_ok())
            .map(|(name, _)| *name)
            .collect()
    }

    fn client(handle: isize, report: &Report) -> Result<()> {
        let hwnd = HWND(handle as *mut _);
        pause();
        // SAFETY: the whole client below makes COM calls on interfaces it created, with
        // out parameters that live for each call.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let root = automation.ElementFromHandle(hwnd)?;
            automation.AddFocusChangedEventHandler(
                None::<&IUIAutomationCacheRequest>,
                &IUIAutomationFocusChangedEventHandler::from(FocusLog(report.clone())),
            )?;
            let properties = [
                UIA_ToggleToggleStatePropertyId,
                UIA_RangeValueValuePropertyId,
                UIA_NamePropertyId,
            ];
            let property_handler =
                IUIAutomationPropertyChangedEventHandler::from(PropertyLog(report.clone()));
            automation.AddPropertyChangedEventHandlerNativeArray(
                &root,
                TreeScope_Subtree,
                None::<&IUIAutomationCacheRequest>,
                &property_handler,
                &properties,
            )?;
            automation.AddStructureChangedEventHandler(
                &root,
                TreeScope_Subtree,
                None::<&IUIAutomationCacheRequest>,
                &IUIAutomationStructureChangedEventHandler::from(StructureLog(report.clone())),
            )?;
            let event_handler = IUIAutomationEventHandler::from(EventLog(report.clone()));
            automation.AddAutomationEventHandler(
                UIA_Invoke_InvokedEventId,
                &root,
                TreeScope_Subtree,
                None::<&IUIAutomationCacheRequest>,
                &event_handler,
            )?;

            walk(&automation, &root, report)?;
            drive(&automation, &root, hwnd, report)?;
        }
        Ok(())
    }

    type Seen = Vec<(usize, String, Vec<&'static str>)>;

    unsafe fn collect(
        walker: &IUIAutomationTreeWalker,
        parent: &IUIAutomationElement,
        depth: usize,
        seen: &mut Seen,
        report: &Report,
    ) -> Result<()> {
        // SAFETY: the caller's contract: live COM interfaces of the client.
        unsafe {
            let mut child = walker.GetFirstChildElement(parent).ok();
            while let Some(element) = child {
                let name = element.CurrentName()?.to_string();
                let owed = owed_patterns(&element);
                report.note(format!(
                    "tree: {}{name} type={} enabled={} patterns={owed:?}",
                    "  ".repeat(depth),
                    element.CurrentControlType()?.0,
                    element.CurrentIsEnabled()?.as_bool(),
                ));
                seen.push((depth, name, owed));
                collect(walker, &element, depth + 1, seen, report)?;
                child = walker.GetNextSiblingElement(&element).ok();
            }
        }
        Ok(())
    }

    /// Walks the tree with the control view, as a screen reader does, and checks the
    /// shape and the patterns each element owes.
    unsafe fn walk(
        automation: &IUIAutomation,
        root: &IUIAutomationElement,
        report: &Report,
    ) -> Result<()> {
        // SAFETY: the caller's contract: live COM interfaces of the client.
        unsafe {
            let walker = automation.ControlViewWalker()?;
            let (name, kind) = (name_of(Some(root)), root.CurrentControlType()?);
            report.check(
                "the root is the window, named by the window's own provider",
                name == "Kit check" && kind == UIA_WindowControlTypeId,
                format!("{name} {}", kind.0),
            );
            let mut seen = Seen::new();
            collect(&walker, root, 1, &mut seen, report)?;
            let expect: [(&str, &[&str]); 4] = [
                ("Connect", &["invoke"]),
                ("Swap", &["toggle"]),
                ("Show statistics", &["toggle"]),
                ("Volume", &["range"]),
            ];
            for (name, owes) in expect {
                let found = seen.iter().find(|(_, n, _)| n == name);
                let ok = found.is_some_and(|(_, _, got)| got.as_slice() == owes);
                report.check(
                    &format!("{name} is in the tree with its patterns"),
                    ok,
                    format!("{:?}", found.map(|f| &f.2)),
                );
            }
        }
        Ok(())
    }

    unsafe fn find(
        automation: &IUIAutomation,
        root: &IUIAutomationElement,
        name: &str,
    ) -> Result<IUIAutomationElement> {
        // SAFETY: the caller's contract: live COM interfaces of the client.
        unsafe {
            let condition =
                automation.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(name))?;
            root.FindFirst(TreeScope_Subtree, &condition)
        }
    }

    unsafe fn focused_name(automation: &IUIAutomation) -> String {
        // SAFETY: the caller's contract: live COM interfaces of the client.
        unsafe { automation.GetFocusedElement() }
            .map_or_else(|e| format!("<{e}>"), |e| name_of(Some(&e)))
    }

    fn post_click(hwnd: HWND, element: &IUIAutomationElement) -> Result<()> {
        // SAFETY: reads a live element's rectangle and posts two messages to the window.
        unsafe {
            let rect = element.CurrentBoundingRectangle()?;
            let mut at = POINT {
                x: (rect.left + rect.right) / 2,
                y: (rect.top + rect.bottom) / 2,
            };
            let _ = ScreenToClient(hwnd, &mut at);
            let lparam = LPARAM(((at.y as isize) << 16) | (at.x as isize & 0xFFFF));
            PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(1), lparam)?;
            PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), lparam)?;
        }
        Ok(())
    }

    fn post_tab(target: HWND) -> Result<()> {
        // SAFETY: posts a key-down and key-up to a window.
        unsafe {
            PostMessageW(
                Some(target),
                WM_KEYDOWN,
                WPARAM(usize::from(VK_TAB.0)),
                LPARAM(1),
            )?;
            PostMessageW(
                Some(target),
                WM_KEYUP,
                WPARAM(usize::from(VK_TAB.0)),
                LPARAM(0xC000_0001u32 as isize),
            )?;
        }
        Ok(())
    }

    /// Drives each control through its automation pattern and through posted input.
    unsafe fn drive(
        automation: &IUIAutomation,
        root: &IUIAutomationElement,
        hwnd: HWND,
        report: &Report,
    ) -> Result<()> {
        // SAFETY: the caller's contract: live COM interfaces of the client.
        unsafe {
            let connect = find(automation, root, "Connect")?;
            connect
                .GetCurrentPattern(UIA_InvokePatternId)?
                .cast::<IUIAutomationInvokePattern>()?
                .Invoke()?;
            pause();
            report.check(
                "Invoke raises the Invoked event",
                report.contains("client heard: event 20009 on Connect"),
                "",
            );

            let stats = find(automation, root, "Show statistics")?;
            let toggle = stats
                .GetCurrentPattern(UIA_TogglePatternId)?
                .cast::<IUIAutomationTogglePattern>()?;
            toggle.Toggle()?;
            pause();
            report.check(
                "Toggle changes the state",
                toggle.CurrentToggleState()? == ToggleState_On,
                "",
            );
            report.check(
                "the toggle state change is announced",
                report.contains("property 30086 changed on Show statistics"),
                "",
            );

            let volume = find(automation, root, "Volume")?;
            let range = volume
                .GetCurrentPattern(UIA_RangeValuePatternId)?
                .cast::<IUIAutomationRangeValuePattern>()?;
            range.SetValue(80.0)?;
            pause();
            report.check(
                "SetValue moves the slider",
                (range.CurrentValue()? - 80.0).abs() < f64::EPSILON,
                range.CurrentValue()?,
            );

            structure_checks(automation, root, hwnd, report)?;

            keyboard(automation, root, hwnd, report)?;

            let swap = find(automation, root, "Swap")?;
            post_click(hwnd, &swap)?;
            pause();
            post_marker(hwnd, 3)?;
            pause();
        }
        Ok(())
    }

    /// An added child is the sender of its own event; what a removed child's event carries is
    /// compared with the runtime id the client knew the child by.
    unsafe fn structure_checks(
        automation: &IUIAutomation,
        root: &IUIAutomationElement,
        hwnd: HWND,
        report: &Report,
    ) -> Result<()> {
        // SAFETY: the caller's contract: live COM interfaces of the client.
        unsafe {
            PostMessageW(Some(hwnd), WM_ADD_TEMP, WPARAM(0), LPARAM(0))?;
            pause();
            let temp = find(automation, root, "Temp")?;
            let array = temp.GetRuntimeId()?;
            let known = read_ints(array);
            let _ = SafeArrayDestroy(array);
            PostMessageW(Some(hwnd), WM_REMOVE_TEMP, WPARAM(0), LPARAM(0))?;
            pause();
            let lines = report.lines();
            report.check(
                "an added child is the sender of its ChildAdded event",
                lines
                    .iter()
                    .any(|l| l.starts_with("client heard: structure 0 sender=Temp")),
                "",
            );
            let removed = lines
                .iter()
                .find(|l| l.starts_with("client heard: structure 1"));
            report.note(format!(
                "ChildRemoved probe: the client knew the child as {known:?}; the event said {removed:?}"
            ));
            report.check(
                "a removed child's runtime id reaches the client as the client knew it",
                removed.is_some_and(|l| l.ends_with(&format!("rid={known:?}"))),
                "",
            );
        }
        Ok(())
    }

    fn post_marker(hwnd: HWND, number: usize) -> Result<()> {
        // SAFETY: posts a message that carries no pointer.
        unsafe { PostMessageW(Some(hwnd), WM_MARKER, WPARAM(number), LPARAM(0)) }
    }

    /// Focus by automation, then Tab as posted messages to the window. The window's log,
    /// between two markers, says where the kit's focus went. What the system reports as the focused element needs the window in
    /// the foreground, which a session without a user at the screen cannot give.
    unsafe fn keyboard(
        automation: &IUIAutomation,
        root: &IUIAutomationElement,
        hwnd: HWND,
        report: &Report,
    ) -> Result<()> {
        // SAFETY: the caller's contract: live COM interfaces of the client.
        unsafe {
            post_marker(hwnd, 1)?;
            pause();
            find(automation, root, "Connect")?.SetFocus()?;
            pause();
            for _ in 0..4 {
                post_tab(hwnd)?;
                pause();
            }
            post_marker(hwnd, 2)?;
            pause();
            if GetForegroundWindow() == hwnd {
                let focused = focused_name(automation);
                report.check(
                    "the system reports the focused element after the round",
                    focused == "Connect",
                    focused,
                );
            } else {
                report.note(
                    "not verified: the element the system reports as focused (needs the window in the foreground)",
                );
            }
        }
        Ok(())
    }
}
