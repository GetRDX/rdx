//! A real-desktop check of the low-level keyboard hook, for a person or a script with a
//! desktop. On one laptop the hook reported that it was installed and its procedure was never
//! called: Windows does not call a process's low-level hook while the process is registered
//! for raw keyboard input (seen on real hardware). This opens the session window as
//! the executable does (the same code: the modules are included from `src/`), which registers
//! it for raw input, turns fullscreen on, brings the window to the front, where it registers
//! again as it gets the keyboard, and then takes the keyboard on the window's thread with the
//! call the window's `settle_hook` makes (`take_keyboard`: raw input off, then the hook on its
//! own thread). Beside it a bare hook of its own on another thread does nothing but count. It
//! injects F13, Tab and Escape with their scan codes (never the Windows key or a modifier) and
//! writes what each hook saw to a file. The hook must be called and must post every key.
//!
//! A second phase stalls the window's thread, as the presenter or the chrome can: a hidden
//! window of that thread sleeps for longer than any `LowLevelHooksTimeout` on a message the
//! driver posts, and while it sleeps the driver injects F13 three more times. A hook that the
//! window's thread serviced would miss those keys and could be dropped; the hook's own thread
//! keeps calling and posting them (`stall_calls_delta`, `stall_posted_delta`). It ends by
//! itself, at the latest after 30 seconds.
//!
//! `hook_check <result>`. The exit status is 0 when the keyboard was taken, the executable's
//! hook procedure was called and posted keys, and it was called for and posted every key of
//! the stall. On a desktop that is locked or disconnected no key is injected, and the result
//! says so (`sent=0`).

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
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use rdx_app_windows::kit::win::enable_per_monitor_dpi;
    use rdx_viewer_core::facade::CursorMode;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
        VIRTUAL_KEY, VK_ESCAPE, VK_TAB,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW,
        GetForegroundWindow, GetMessageW, PostMessageW, PostThreadMessageW, RegisterClassW,
        SetForegroundWindow, SetWindowsHookExW, UnhookWindowsHookEx, HWND_MESSAGE, MSG,
        WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_QUIT, WM_SYSCOMMAND,
        WNDCLASSW,
    };

    use crate::input::win::{hook_stats, low_level_hooks_timeout, remove_hook, take_keyboard};
    use crate::window::win::run_messages;
    use crate::window::win::shell::{Options, Shell, CLASS};

    /// The window's own fullscreen command (`shell::COMMAND_FULLSCREEN`).
    const COMMAND_FULLSCREEN: usize = 0x0010;
    /// F13 has no named constant and no key of a keyboard sends it, so it cannot type anything.
    const VK_F13: u16 = 0x7C;
    /// The set-1 scan codes of the keys injected: the hook forwards a key by its scan code,
    /// and F13 has no other way in.
    const SCAN_F13: u16 = 0x64;
    const SCAN_TAB: u16 = 0x0f;
    const SCAN_ESCAPE: u16 = 0x01;
    const PRESSES_PER_KEY: usize = 3;
    /// Three keys, each pressed `PRESSES_PER_KEY` times, down and up, and F13 as many times
    /// again during the stall.
    const EXPECTED_EVENTS: u32 = 4 * PRESSES_PER_KEY as u32 * 2;
    const WATCHDOG: Duration = Duration::from_secs(30);
    /// Posted by the driver to the hidden window, which then sleeps for `STALL`.
    const WM_STALL: u32 = WM_APP + 0x70;
    /// Posted by the driver to the hidden window, which then takes the keyboard for the
    /// session window, on the window's thread as `settle_hook` does.
    const WM_TAKE: u32 = WM_APP + 0x71;
    /// How long the driver waits for the keyboard to be taken.
    const TAKE_WAIT: Duration = Duration::from_secs(2);
    /// Longer than any `LowLevelHooksTimeout` Windows honours (it caps the value at one
    /// second), and long enough for the stall's keys to be injected inside it.
    const STALL: Duration = Duration::from_millis(2000);
    /// How long the driver lets the window's thread get into the stall before it injects.
    const STALL_LEAD: Duration = Duration::from_millis(200);
    /// F13 pressed `PRESSES_PER_KEY` times during the stall, down and up.
    const STALL_EVENTS: u64 = PRESSES_PER_KEY as u64 * 2;

    /// Calls of the control hook with a code that is not negative, as the executable's hook
    /// counts its own.
    static CONTROL_CALLS: AtomicU64 = AtomicU64::new(0);
    static IS_FOREGROUND: AtomicBool = AtomicBool::new(false);
    static SENT: AtomicU32 = AtomicU32::new(0);
    static SEND_ERROR: AtomicU32 = AtomicU32::new(0);
    /// What the executable's hook counted when the driver looked, as calls, matched, posted and
    /// post-failed; the driver is the only writer.
    static RDX_COUNTS: [AtomicU64; 4] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    /// `i32::MIN` until `take_keyboard` answered; 0 is ok, any other value is the error code.
    static INSTALL: AtomicI32 = AtomicI32::new(i32::MIN);
    /// The same for its removal of the raw keyboard registration.
    static RAW_REMOVAL: AtomicI32 = AtomicI32::new(i32::MIN);
    /// The session window, for the hidden window to take the keyboard for.
    static SESSION_WINDOW: AtomicIsize = AtomicIsize::new(0);
    /// How many more calls each hook had across the stall, the executable's and the control's;
    /// `u64::MAX` until the driver measured.
    static STALL_CALLS_DELTA: AtomicU64 = AtomicU64::new(u64::MAX);
    static STALL_CONTROL_DELTA: AtomicU64 = AtomicU64::new(u64::MAX);
    /// How many more keys the executable's hook posted across the stall.
    static STALL_POSTED_DELTA: AtomicU64 = AtomicU64::new(u64::MAX);
    /// Whether the window's thread was still asleep when the driver read the stall's counts,
    /// so that the keys were seen while it pumped nothing.
    static WAS_STALLED: AtomicBool = AtomicBool::new(false);
    static IS_STALLING: AtomicBool = AtomicBool::new(false);

    /// The hidden window's procedure: on `WM_STALL` it holds the window's thread, which pumps
    /// every window of it, for `STALL`; on `WM_TAKE` it takes the keyboard for the session
    /// window.
    unsafe extern "system" fn stall_procedure(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_TAKE {
            let session = HWND(SESSION_WINDOW.load(Ordering::SeqCst) as *mut _);
            let taking = take_keyboard(session);
            RAW_REMOVAL.store(taking.removal.err().unwrap_or(0), Ordering::SeqCst);
            INSTALL.store(taking.outcome().err().unwrap_or(0), Ordering::SeqCst);
            return LRESULT(0);
        }
        if msg == WM_STALL {
            IS_STALLING.store(true, Ordering::SeqCst);
            std::thread::sleep(STALL);
            IS_STALLING.store(false, Ordering::SeqCst);
            return LRESULT(0);
        }
        // SAFETY: the default handling of this window's own message.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// A message-only window of this thread that the driver can make stall it.
    fn stall_window() -> Option<HWND> {
        // SAFETY: registers a class of this module whose procedure is a function of it, and
        // makes one message-only window of it on this thread.
        unsafe {
            let module = GetModuleHandleW(None).ok()?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(stall_procedure),
                hInstance: module.into(),
                lpszClassName: w!("RdxHookCheckStall"),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return None;
            }
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("RdxHookCheckStall"),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(module.into()),
                None,
            )
            .ok()
        }
    }

    /// A hook that only counts and always passes the key on, so it cannot be what hides keys.
    unsafe extern "system" fn control_procedure(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 {
            CONTROL_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: passes on the values this procedure was given, unchanged.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    /// Installs the control hook on this thread and pumps its messages until `WM_QUIT`. The
    /// thread's id goes back through `ready` so the caller can stop it.
    fn control(ready: mpsc::Sender<u32>) {
        // SAFETY: plain queries and a hook whose procedure is a function of this module, which
        // is loaded for as long as the process runs; the hook is removed on this thread.
        unsafe {
            let hook = GetModuleHandleW(None).and_then(|module| {
                SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(control_procedure),
                    Some(module.into()),
                    0,
                )
            });
            let _ = ready.send(GetCurrentThreadId());
            let mut message = MSG::default();
            // A low-level hook is called from its thread's message loop, so the loop is what
            // keeps it alive; GetMessageW returns 0 for WM_QUIT and -1 on failure.
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {}
            if let Ok(hook) = hook {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
    }

    fn key_event((key, scan): (u16, u16), flags: KEYBD_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(key),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    /// Presses and releases a key, given by its virtual key and its scan code.
    fn press(key: (u16, u16)) {
        for event in [
            key_event(key, KEYBD_EVENT_FLAGS(0)),
            key_event(key, KEYEVENTF_KEYUP),
        ] {
            // SAFETY: one event that lives for the call, with the size of its type.
            let inserted = unsafe { SendInput(&[event], std::mem::size_of::<INPUT>() as i32) };
            SENT.fetch_add(inserted, Ordering::SeqCst);
            if inserted == 0 {
                // SAFETY: reads this thread's last error, right after the call that set it.
                SEND_ERROR.store(unsafe { GetLastError() }.0, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Makes the window's thread stall and injects F13 while it sleeps, then records how many
    /// more calls each hook had. The counts are read before the stall ends.
    fn drive_stall(staller: isize) {
        let before = (
            hook_stats().calls,
            CONTROL_CALLS.load(Ordering::SeqCst),
            hook_stats().posted,
        );
        // SAFETY: posting returns at once, and a window that is gone refuses.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(staller as *mut _)),
                WM_STALL,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if posted.is_err() {
            return;
        }
        std::thread::sleep(STALL_LEAD);
        for _ in 0..PRESSES_PER_KEY {
            press((VK_F13, SCAN_F13));
        }
        std::thread::sleep(Duration::from_millis(200));
        WAS_STALLED.store(IS_STALLING.load(Ordering::SeqCst), Ordering::SeqCst);
        let after = (
            hook_stats().calls,
            CONTROL_CALLS.load(Ordering::SeqCst),
            hook_stats().posted,
        );
        STALL_CALLS_DELTA.store(after.0.saturating_sub(before.0), Ordering::SeqCst);
        STALL_CONTROL_DELTA.store(after.1.saturating_sub(before.1), Ordering::SeqCst);
        STALL_POSTED_DELTA.store(after.2.saturating_sub(before.2), Ordering::SeqCst);
        // The window's thread wakes before the window is asked to close.
        std::thread::sleep(STALL);
    }

    /// Has the hidden window take the keyboard for the session window, after the session
    /// window got the keyboard and registered for raw input again, and waits for the answer.
    fn take(staller: isize) {
        std::thread::sleep(Duration::from_millis(300));
        // SAFETY: posting returns at once, and a window that is gone refuses.
        let posted =
            unsafe { PostMessageW(Some(HWND(staller as *mut _)), WM_TAKE, WPARAM(0), LPARAM(0)) };
        if posted.is_err() {
            return;
        }
        let deadline = std::time::Instant::now() + TAKE_WAIT;
        while INSTALL.load(Ordering::SeqCst) == i32::MIN && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Brings the window to the front, takes the keyboard ([`take`]), injects the keys, waits
    /// for the hooks to be called and records what they counted; then stalls the window's
    /// thread and injects again ([`drive_stall`]); then the window is asked to close, as its
    /// close button asks.
    fn drive(window: isize, staller: Option<isize>) {
        std::thread::sleep(Duration::from_millis(1500));
        let handle = HWND(window as *mut _);
        // SAFETY: plain calls with a window handle; a window that is gone refuses.
        let is_front = unsafe {
            let _ = SetForegroundWindow(handle);
            GetForegroundWindow() == handle
        };
        IS_FOREGROUND.store(is_front, Ordering::SeqCst);
        if let Some(staller) = staller {
            take(staller);
        }
        // Only keys that type nothing and open nothing: never the Windows key or a modifier.
        for key in [
            (VK_F13, SCAN_F13),
            (VK_TAB.0, SCAN_TAB),
            (VK_ESCAPE.0, SCAN_ESCAPE),
        ] {
            for _ in 0..PRESSES_PER_KEY {
                press(key);
            }
        }
        std::thread::sleep(Duration::from_secs(1));
        let stats = hook_stats();
        for (slot, value) in
            RDX_COUNTS
                .iter()
                .zip([stats.calls, stats.matched, stats.posted, stats.post_failed])
        {
            slot.store(value, Ordering::SeqCst);
        }
        if let Some(staller) = staller {
            drive_stall(staller);
        }
        // SAFETY: posting returns at once, and a window that is gone refuses. The hook is
        // removed by the main thread after its messages ended.
        let _ = unsafe { PostMessageW(Some(handle), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }

    fn write(result: &str, text: &str) -> bool {
        let pending = format!("{result}.part");
        std::fs::write(&pending, text)
            .and_then(|()| std::fs::rename(&pending, result))
            .is_ok()
    }

    fn outcome_line(name: &str, outcome: &AtomicI32) -> String {
        match outcome.load(Ordering::SeqCst) {
            i32::MIN => format!("{name}=unknown"),
            0 => format!("{name}=ok"),
            code => format!("{name}=err {code}"),
        }
    }

    fn measured(value: &AtomicU64) -> String {
        match value.load(Ordering::SeqCst) {
            u64::MAX => "unknown".to_owned(),
            value => value.to_string(),
        }
    }

    fn counts() -> String {
        let rdx = |index: usize| RDX_COUNTS[index].load(Ordering::SeqCst);
        let timeout = low_level_hooks_timeout().map_or("unset".to_owned(), |ms| ms.to_string());
        format!(
            "{}\n{}\nforeground={}\nsent={} of expected {EXPECTED_EVENTS}\nsend_error={}\nrdx_calls={} rdx_matched={} rdx_posted={} rdx_post_failed={}\ncontrol_calls={}\nlow_level_hooks_timeout={timeout}\nstall_calls_delta={} of expected {STALL_EVENTS}\nstall_posted_delta={}\nstall_control_delta={}\nstall_held={}",
            outcome_line("raw_removal", &RAW_REMOVAL),
            outcome_line("install", &INSTALL),
            u8::from(IS_FOREGROUND.load(Ordering::SeqCst)),
            SENT.load(Ordering::SeqCst),
            SEND_ERROR.load(Ordering::SeqCst),
            rdx(0),
            rdx(1),
            rdx(2),
            rdx(3),
            CONTROL_CALLS.load(Ordering::SeqCst),
            measured(&STALL_CALLS_DELTA),
            measured(&STALL_POSTED_DELTA),
            measured(&STALL_CONTROL_DELTA),
            u8::from(WAS_STALLED.load(Ordering::SeqCst)),
        )
    }

    pub fn run() -> ExitCode {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let [result] = arguments.as_slice() else {
            eprintln!("usage: hook_check <result>");
            return ExitCode::from(2);
        };
        let watched = result.clone();
        std::thread::spawn(move || {
            std::thread::sleep(WATCHDOG);
            write(&watched, &format!("error=watchdog\n{}\n", counts()));
            std::process::exit(3);
        });
        enable_per_monitor_dpi();
        // SAFETY: initialises COM for this thread, which becomes the window's.
        let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let opened = Shell::open(Options {
            name: "Hook check".to_owned(),
            title: rdx_viewer_core::facade::window_title("Hook check".to_owned()),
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
        let _shell = match opened {
            Ok(shell) => shell,
            Err(error) => {
                write(result, &format!("com_ok={}\nerror={error}\n", com.is_ok()));
                return ExitCode::FAILURE;
            }
        };
        // SAFETY: looks this thread's own window up by its class.
        let Some(window) = (unsafe { FindWindowW(CLASS, None) }).ok() else {
            write(result, "error=window not found\n");
            return ExitCode::FAILURE;
        };
        let handle = window.0 as isize;
        // The message is queued and handled once the loop below runs, as the window's own
        // fullscreen key would.
        // SAFETY: posting returns at once.
        let _ = unsafe {
            PostMessageW(
                Some(window),
                WM_SYSCOMMAND,
                WPARAM(COMMAND_FULLSCREEN),
                LPARAM(0),
            )
        };
        SESSION_WINDOW.store(handle, Ordering::SeqCst);
        let staller = stall_window();

        let (ready, control_id) = mpsc::channel();
        let control = std::thread::spawn(move || control(ready));
        let control_id = control_id.recv().ok();
        let stall_handle = staller.map(|staller| staller.0 as isize);
        let driver = std::thread::spawn(move || drive(handle, stall_handle));
        run_messages();
        // The hook runs on its own thread; any thread may remove it, and this one does once
        // the window is gone.
        remove_hook();
        if let Some(staller) = staller {
            // SAFETY: the window this thread made.
            let _ = unsafe { DestroyWindow(staller) };
        }
        let is_driven = driver.join().is_ok();
        if let Some(id) = control_id {
            // SAFETY: posting returns at once, and a thread that is gone refuses.
            let _ = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        let _ = control.join();
        crate::window::win::shell::forget();
        let text = format!("{}\ndriven={is_driven}\nclosed=true\n", counts());
        let is_all = |delta: &AtomicU64| {
            let delta = delta.load(Ordering::SeqCst);
            delta != u64::MAX && delta >= STALL_EVENTS
        };
        let is_stall_counted = is_all(&STALL_CALLS_DELTA) && is_all(&STALL_POSTED_DELTA);
        let is_taken = INSTALL.load(Ordering::SeqCst) == 0;
        let is_called = RDX_COUNTS[0].load(Ordering::SeqCst) > 0;
        let is_posted = RDX_COUNTS[2].load(Ordering::SeqCst) > 0;
        if write(result, &text) && is_taken && is_called && is_posted && is_stall_counted {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}
