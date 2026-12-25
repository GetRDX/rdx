//! The Win32 edge of the session view's input: raw keyboard records, the low-level keyboard
//! hook and cursors made of the host's shapes.
//!
//! The hook is the one thing here that reaches past the window: it is called for every key
//! of the desktop while it is held. Its procedure reads one struct, posts one message and
//! returns; it takes no lock, waits for nothing and never calls the core. Its handle lives
//! in a static so that every way out of the process can remove it ([`remove_hook`]).
//!
//! The window has the keyboard one way at a time: raw input, or the hook. Windows does not
//! call a process's low-level hook while the process is registered for raw keyboard input
//! (seen on real hardware), so [`take_keyboard`]
//! removes the registration before it installs the hook, and [`give_back_keyboard`] removes
//! the hook before it registers again.
//!
//! Windows calls a low-level hook on the thread that installed it, from that thread's message
//! loop, and drops it without a word once one call waits past `LowLevelHooksTimeout`. The
//! window's thread stalls for longer than that (the presenter, the chrome), so the hook is
//! installed on a thread of its own that does nothing else: it pumps its messages, installs
//! when asked ([`install_hook`]) and runs the procedure. A stall of the window then delays the
//! keys the hook posted to it, and cannot take the hook away.

use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, MOUSE_MOVE_RELATIVE,
    RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD,
    RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateIconIndirect, DestroyIcon, GetMessageW, PeekMessageW, PostMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HCURSOR, HHOOK, HICON, ICONINFO,
    KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_APP,
};

use super::cursor::{mask, Pixels};
use super::hook::forwarded_key;
use super::raw_keys::RawKey;

/// Posted by the hook to the session window for a key it forwards: `wparam` is the key's
/// code for `platform_key`, `lparam` 1 for a press and 0 for a release. The kit's own
/// message is `WM_APP + 0x50`.
pub const WM_HOOK_KEY: u32 = WM_APP + 0x11;

/// Posted to the hook's thread when an install waits in its queue. A thread message: the
/// thread has no window.
const WM_HOOK_REQUEST: u32 = WM_APP + 0x12;

/// How long the window's thread waits for the hook's thread to start and to answer an install.
/// That thread does nothing but this and the procedure, so it answers at once; the bound is
/// only for a system too loaded to run it, and a window waiting past it would itself be the
/// stall the thread exists to avoid.
const ANSWER_WAIT: Duration = Duration::from_millis(500);
/// `install_hook`'s error when the hook's thread did not answer in time:
/// HRESULT_FROM_WIN32(ERROR_TIMEOUT).
const ANSWER_TIMED_OUT: i32 = 0x8007_05B4_u32 as i32;
/// `install_hook`'s error when there is no hook thread to ask (it could not be started, or it
/// is gone): HRESULT_FROM_WIN32(ERROR_INVALID_THREAD_ID).
const THREAD_UNAVAILABLE: i32 = 0x8007_05A4_u32 as i32;

/// The generic desktop usage page and its mouse and keyboard usages.
const USAGE_PAGE_GENERIC: u16 = 1;
const USAGE_MOUSE: u16 = 2;
const USAGE_KEYBOARD: u16 = 6;

/// Asks for the mouse's raw records while `hwnd` is the foreground window. Registered
/// independently of the keyboard so raw mouse motion keeps arriving while `WH_KEYBOARD_LL` is
/// active. Returns whether registration succeeded.
pub fn register_raw_mouse(hwnd: HWND) -> bool {
    let devices = [RAWINPUTDEVICE {
        usUsagePage: USAGE_PAGE_GENERIC,
        usUsage: USAGE_MOUSE,
        dwFlags: Default::default(),
        hwndTarget: hwnd,
    }];
    // SAFETY: one device record of the size given, naming a window of this thread.
    unsafe { RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }
        .is_ok()
}

/// Ends the process's raw mouse records, whichever window they went to. A removal names no
/// window.
pub fn unregister_raw_mouse() -> bool {
    let devices = [RAWINPUTDEVICE {
        usUsagePage: USAGE_PAGE_GENERIC,
        usUsage: USAGE_MOUSE,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    }];
    // SAFETY: one device record of the size given, with no window, as a removal must have.
    unsafe { RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }
        .is_ok()
}

/// Pure rule governing whether `hwnd` may register process-wide raw keyboard input.
/// Windows stops delivering `WH_KEYBOARD_LL` once a process registers raw keyboard input, so
/// registration is refused while any low-level hook is active (`hook != 0`) or while another
/// window owns `HOOK_WINDOW`.
fn can_register_raw_keyboard_state(hook: isize, hook_window: isize, hwnd: isize) -> bool {
    hook == 0 && (hook_window == 0 || hook_window == hwnd)
}

/// Whether `hwnd` may register process-wide raw keyboard input without disrupting an active
/// or owned `WH_KEYBOARD_LL` hook.
pub fn can_register_raw_keyboard(hwnd: HWND) -> bool {
    can_register_raw_keyboard_state(
        HOOK.load(Ordering::SeqCst),
        HOOK_WINDOW.load(Ordering::SeqCst),
        hwnd.0 as isize,
    )
}

/// Asks for the keyboard's raw records while `hwnd` is the foreground window. The window
/// keeps its ordinary key messages too. A process has one target for the keyboard, the
/// window of the last call, so each window calls this again when it gets the keyboard.
///
/// Never registers while a `WH_KEYBOARD_LL` hook is active (`HOOK != 0`) or another window
/// owns `HOOK_WINDOW`, since Windows stops calling the process's low-level hook once raw
/// keyboard input is registered.
pub fn register_raw_keyboard(hwnd: HWND) -> windows::core::Result<()> {
    if !can_register_raw_keyboard(hwnd) {
        return Ok(());
    }
    let devices = [RAWINPUTDEVICE {
        usUsagePage: USAGE_PAGE_GENERIC,
        usUsage: USAGE_KEYBOARD,
        dwFlags: Default::default(),
        hwndTarget: hwnd,
    }];
    // SAFETY: one device record of the size given, naming a window of this thread.
    unsafe { RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }?;
    RAW_KEYBOARD_WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
    Ok(())
}

/// Ends the process's raw keyboard records, whichever window they went to. A removal names no
/// window.
pub fn unregister_raw_keyboard() -> windows::core::Result<()> {
    let devices = [RAWINPUTDEVICE {
        usUsagePage: USAGE_PAGE_GENERIC,
        usUsage: USAGE_KEYBOARD,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    }];
    // SAFETY: one device record of the size given, with no window, as a removal must have.
    unsafe { RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }?;
    RAW_KEYBOARD_WINDOW.store(0, Ordering::SeqCst);
    Ok(())
}

/// Ends the process's raw keyboard records only if `hwnd` is currently their registered target,
/// so an unfocused or closing window cannot disturb another focused window's registration.
pub fn unregister_raw_keyboard_for(hwnd: HWND) -> windows::core::Result<()> {
    if RAW_KEYBOARD_WINDOW.load(Ordering::SeqCst) == hwnd.0 as isize {
        unregister_raw_keyboard()
    } else {
        Ok(())
    }
}

/// What [`take_keyboard`] did, each step with the system's error code when it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taking {
    pub removal: Result<(), i32>,
    /// None when the removal failed, and nothing was installed.
    pub install: Option<Result<(), i32>>,
    /// The registration made again after a failure, for `hwnd`.
    pub restored: Option<Result<(), i32>>,
}

impl Taking {
    /// Whether the hook is held: the window now has its keys from the hook alone.
    pub fn is_held(&self) -> bool {
        self.install == Some(Ok(()))
    }

    /// How the install ended, with the removal's error when nothing was installed.
    pub fn outcome(&self) -> Result<(), i32> {
        self.install.unwrap_or(self.removal)
    }
}

/// Gives `hwnd` every key through the hook: removes the process's raw keyboard registration,
/// without which Windows does not call the hook, and installs the hook. When either fails the
/// window gets its keys from raw input again, as before: a removal that failed installs
/// nothing, since the hook would then not be called, or would be called beside raw input and
/// give each key twice.
pub fn take_keyboard(hwnd: HWND) -> Taking {
    let removal = unregister_raw_keyboard().map_err(|error| error.code().0);
    let install = removal.is_ok().then(|| install_hook(hwnd));
    let restored = (install != Some(Ok(())) && can_register_raw_keyboard(hwnd))
        .then(|| register_raw_keyboard(hwnd).map_err(|error| error.code().0));
    Taking {
        removal,
        install,
        restored,
    }
}

/// Removes the hook if `hwnd` holds it ([`remove_hook_for`]) and registers `hwnd` for raw
/// keyboard records again only when no other window holds the hook.
pub fn give_back_keyboard(hwnd: HWND) -> Result<(), i32> {
    remove_hook_for(hwnd);
    if !can_register_raw_keyboard(hwnd) {
        return Ok(());
    }
    register_raw_keyboard(hwnd).map_err(|error| error.code().0)
}

/// The mouse record of a `WM_INPUT` (`RIM_TYPEMOUSE`) message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawMouse {
    /// Whether `last_x` and `last_y` are relative motion (`MOUSE_MOVE_RELATIVE`) rather than
    /// absolute coordinates (`MOUSE_MOVE_ABSOLUTE`).
    pub is_relative: bool,
    pub last_x: i32,
    pub last_y: i32,
    pub button_flags: u16,
}

impl RawMouse {
    /// Whether the record reports pointer motion (non-zero relative delta, or an absolute
    /// coordinate update rather than a button-only event).
    pub fn has_motion(self) -> bool {
        if self.is_relative {
            self.last_x != 0 || self.last_y != 0
        } else {
            self.button_flags == 0 || self.last_x != 0 || self.last_y != 0
        }
    }
}

/// A keyboard or mouse record read from a `WM_INPUT` message without allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawInputEvent {
    Keyboard(RawKey),
    Mouse(RawMouse),
}

fn parse_raw_input(input: &RAWINPUT) -> Option<RawInputEvent> {
    if input.header.dwType == RIM_TYPEKEYBOARD.0 {
        // SAFETY: the record's type says that the union holds a keyboard record.
        let key = unsafe { input.data.keyboard };
        return Some(RawInputEvent::Keyboard(RawKey {
            make: key.MakeCode,
            flags: key.Flags,
            vkey: key.VKey,
        }));
    }
    if input.header.dwType == RIM_TYPEMOUSE.0 {
        // SAFETY: the record's type says that the union holds a mouse record.
        let mouse = unsafe { input.data.mouse };
        // SAFETY: `usButtonFlags` is valid for every `RAWMOUSE` record.
        let button_flags = unsafe { mouse.Anonymous.Anonymous.usButtonFlags };
        let is_relative = (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) == MOUSE_MOVE_RELATIVE.0;
        return Some(RawInputEvent::Mouse(RawMouse {
            is_relative,
            last_x: mouse.lLastX,
            last_y: mouse.lLastY,
            button_flags,
        }));
    }
    None
}

/// The keyboard or mouse record of a `WM_INPUT` message, or None when it is another device's
/// or cannot be read.
pub fn raw_input_event(lparam: LPARAM) -> Option<RawInputEvent> {
    let mut input = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    // SAFETY: the buffer is a RAWINPUT of the size given, and the handle is the message's.
    let read = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut _),
            RID_INPUT,
            Some((&mut input as *mut RAWINPUT).cast()),
            &mut size,
            std::mem::size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX {
        return None;
    }
    parse_raw_input(&input)
}

/// The hook that is held, or 0.
static HOOK: AtomicIsize = AtomicIsize::new(0);
/// The window the hook posts to.
static HOOK_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// The window currently registered as the process's raw keyboard target, or 0.
static RAW_KEYBOARD_WINDOW: AtomicIsize = AtomicIsize::new(0);

// Counts of what the hook procedure did, for the key log. They are numbers of calls and never
// say which key; relaxed atomics keep the procedure fast.
static HOOK_CALLS: AtomicU64 = AtomicU64::new(0);
static HOOK_MATCHED: AtomicU64 = AtomicU64::new(0);
static HOOK_POSTED: AtomicU64 = AtomicU64::new(0);
static HOOK_POST_FAILED: AtomicU64 = AtomicU64::new(0);

/// What the hook procedure has done since the process began.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HookStats {
    /// Calls with a code that is not negative.
    pub calls: u64,
    /// Calls for a key the hook forwards.
    pub matched: u64,
    /// Forwarded keys posted to the window.
    pub posted: u64,
    /// Forwarded keys the post refused, which were left to the system.
    pub post_failed: u64,
}

/// A snapshot of the hook's counts.
pub fn hook_stats() -> HookStats {
    HookStats {
        calls: HOOK_CALLS.load(Ordering::Relaxed),
        matched: HOOK_MATCHED.load(Ordering::Relaxed),
        posted: HOOK_POSTED.load(Ordering::Relaxed),
        post_failed: HOOK_POST_FAILED.load(Ordering::Relaxed),
    }
}

/// Installs the hook for `hwnd` on the hook's thread, which starts the first time. Err holds
/// the system's error code when it refused, or `ANSWER_TIMED_OUT` or `THREAD_UNAVAILABLE`.
///
/// The caller waits for the answer, at most `ANSWER_WAIT`: the gate must know at once whether
/// the hook is held. An install the caller stopped waiting for is undone by the hook's thread,
/// so a hook is never held that the caller was told failed.
pub fn install_hook(hwnd: HWND) -> Result<(), i32> {
    remove_hook();
    HOOK_WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
    let outcome = (|| {
        let deadline = Instant::now() + ANSWER_WAIT;
        let (thread, requests) = hook_thread(deadline)?;
        let answer = Arc::new(Answer::default());
        if requests.send(Arc::clone(&answer)).is_err() {
            forget_hook_thread();
            return Err(THREAD_UNAVAILABLE);
        }
        // SAFETY: posting returns at once, and a thread that is gone refuses.
        let woken = unsafe { PostThreadMessageW(thread, WM_HOOK_REQUEST, WPARAM(0), LPARAM(0)) };
        if let Err(error) = woken {
            forget_hook_thread();
            return answer.give_up().unwrap_or(Err(error.code().0));
        }
        answer.wait(deadline)
    })();
    if outcome.is_err() {
        let _ =
            HOOK_WINDOW.compare_exchange(hwnd.0 as isize, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
    outcome
}

/// Where an install stands between the window's thread and the hook's.
#[derive(Clone, Copy, Default)]
enum Reply {
    #[default]
    Waiting,
    Answered(Result<(), i32>),
    /// The caller stopped waiting: whatever the hook's thread installs it removes again.
    Abandoned,
}

/// One install asked of the hook's thread. Both sides decide under its lock, so an answer
/// either reaches the caller or is undone, never both and never neither.
#[derive(Default)]
struct Answer {
    reply: Mutex<Reply>,
    answered: Condvar,
}

impl Answer {
    /// The caller's side: the answer, or `ANSWER_TIMED_OUT` once the deadline passed.
    fn wait(&self, deadline: Instant) -> Result<(), i32> {
        let Ok(reply) = self.reply.lock() else {
            return Err(THREAD_UNAVAILABLE);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let waited = self
            .answered
            .wait_timeout_while(reply, left, |reply| matches!(reply, Reply::Waiting));
        let Ok((mut reply, _)) = waited else {
            return Err(THREAD_UNAVAILABLE);
        };
        match *reply {
            Reply::Answered(outcome) => outcome,
            Reply::Waiting => {
                *reply = Reply::Abandoned;
                Err(ANSWER_TIMED_OUT)
            }
            Reply::Abandoned => Err(ANSWER_TIMED_OUT),
        }
    }

    /// The caller stops waiting now: None, or the answer when it had already come.
    fn give_up(&self) -> Option<Result<(), i32>> {
        let mut reply = self.reply.lock().ok()?;
        match *reply {
            Reply::Answered(outcome) => Some(outcome),
            Reply::Waiting | Reply::Abandoned => {
                *reply = Reply::Abandoned;
                None
            }
        }
    }

    /// The hook thread's side. The install itself runs outside the lock, so a caller whose
    /// time is up is never held by it; the hook is kept only if the caller still waits.
    fn serve(&self) {
        let is_waiting = self
            .reply
            .lock()
            .is_ok_and(|reply| matches!(*reply, Reply::Waiting));
        if !is_waiting {
            return;
        }
        // SAFETY: the procedure is a function of this module, which is loaded for as long as
        // the process runs; the hook is this thread's, which pumps the messages it is called
        // from.
        let installed = unsafe {
            GetModuleHandleW(None).and_then(|module| {
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_procedure), Some(module.into()), 0)
            })
        };
        let Ok(mut reply) = self.reply.lock() else {
            if let Ok(hook) = installed {
                // SAFETY: the hook just installed, which nobody else has seen.
                let _ = unsafe { UnhookWindowsHookEx(hook) };
            }
            return;
        };
        if matches!(*reply, Reply::Abandoned) {
            if let Ok(hook) = installed {
                // SAFETY: as above: the caller was told that no hook is held.
                let _ = unsafe { UnhookWindowsHookEx(hook) };
            }
            return;
        }
        *reply = Reply::Answered(match installed {
            Ok(hook) => {
                let earlier = HOOK.swap(hook.0 as isize, Ordering::SeqCst);
                if earlier != 0 {
                    // SAFETY: a handle `install_hook` stored, taken out exactly once.
                    let _ = unsafe { UnhookWindowsHookEx(HHOOK(earlier as *mut _)) };
                }
                Ok(())
            }
            Err(error) => Err(error.code().0),
        });
        self.answered.notify_one();
    }
}

/// The hook's thread, one for the process, kept once it started.
enum HookThread {
    Absent,
    /// Spawned, and not yet said that its queue is there.
    Starting {
        ready: Receiver<u32>,
        requests: Sender<Arc<Answer>>,
    },
    Running {
        id: u32,
        requests: Sender<Arc<Answer>>,
    },
}

static HOOK_THREAD: Mutex<HookThread> = Mutex::new(HookThread::Absent);

/// The hook thread's id and the way to it, starting it if there is none. A thread that is slow
/// to start is waited for again by the next install rather than started twice.
fn hook_thread(deadline: Instant) -> Result<(u32, Sender<Arc<Answer>>), i32> {
    let mut thread = HOOK_THREAD.lock().map_err(|_| THREAD_UNAVAILABLE)?;
    if matches!(*thread, HookThread::Absent) {
        *thread = start_hook_thread()?;
    }
    if let HookThread::Starting { ready, requests } = &*thread {
        let left = deadline.saturating_duration_since(Instant::now());
        match ready.recv_timeout(left) {
            Ok(id) => {
                let requests = requests.clone();
                *thread = HookThread::Running { id, requests };
            }
            Err(RecvTimeoutError::Timeout) => return Err(ANSWER_TIMED_OUT),
            Err(RecvTimeoutError::Disconnected) => {
                *thread = HookThread::Absent;
                return Err(THREAD_UNAVAILABLE);
            }
        }
    }
    match &*thread {
        HookThread::Running { id, requests } => Ok((*id, requests.clone())),
        HookThread::Absent | HookThread::Starting { .. } => Err(THREAD_UNAVAILABLE),
    }
}

fn start_hook_thread() -> Result<HookThread, i32> {
    let (ready_sender, ready) = mpsc::channel();
    let (requests, waiting) = mpsc::channel();
    std::thread::Builder::new()
        .name("keyboard hook".to_owned())
        .spawn(move || serve_hook(&ready_sender, &waiting))
        .map_err(|_| THREAD_UNAVAILABLE)?;
    Ok(HookThread::Starting { ready, requests })
}

/// The hook thread is gone: the next install starts another.
fn forget_hook_thread() {
    if let Ok(mut thread) = HOOK_THREAD.lock() {
        *thread = HookThread::Absent;
    }
}

/// The hook thread's whole life: it makes its queue, says so, and then pumps its messages,
/// which is what keeps a low-level hook of this thread called. It handles no window.
fn serve_hook(ready: &Sender<u32>, waiting: &Receiver<Arc<Answer>>) {
    let mut message = MSG::default();
    // SAFETY: a peek of this thread's own queue, which makes the queue that posts to the
    // thread need, with a message that lives for the call; GetCurrentThreadId is a query.
    let id = unsafe {
        let _ = PeekMessageW(&mut message, None, WM_APP, WM_APP, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    if ready.send(id).is_err() {
        return;
    }
    // SAFETY: this thread's own message loop, with a message that lives for the calls;
    // GetMessageW returns 0 for WM_QUIT and -1 on failure.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        if message.message == WM_HOOK_REQUEST {
            while let Ok(answer) = waiting.try_recv() {
                answer.serve();
            }
        }
    }
}

/// Removes the hook if `hwnd` holds it. Another window of the app may hold it meanwhile, and
/// one window going away or giving up input must not take its hook.
pub fn remove_hook_for(hwnd: HWND) {
    if HOOK_WINDOW.load(Ordering::SeqCst) == hwnd.0 as isize {
        remove_hook();
    }
}

/// Removes the hook if it is held. Safe to call from any way out of the process and from any
/// thread: `UnhookWindowsHookEx` takes the handle from any thread, so this never waits for the
/// hook's thread, and the swap lets exactly one caller remove a handle.
pub fn remove_hook() {
    let hook = HOOK.swap(0, Ordering::SeqCst);
    HOOK_WINDOW.store(0, Ordering::SeqCst);
    if hook != 0 {
        // SAFETY: the handle is the one `install_hook` stored, taken out exactly once.
        let _ = unsafe { UnhookWindowsHookEx(HHOOK(hook as *mut _)) };
    }
}

/// Runs on the hook's thread. Windows waits for it before it goes on to the next input, and the
/// post has queued the key for the window by then, as when the procedure ran on the window's
/// thread: moving it changes no order. (A posted message is taken ahead of input already
/// waiting in the window's queue, raw input among it; that was so before as well.)
///
/// A key it forwards is swallowed, except a release of a key the system holds down: its press
/// came before the hook, so the system saw it, and without the release the system would hold
/// the key down after the hook goes (Control, Alt and Shift of the chord that turned fullscreen
/// on). Windows calls the procedure before it updates the key's asynchronous state, so
/// `GetAsyncKeyState` gives the state from before this event, and a press the hook swallowed
/// never set it. That reading is the documented one of `LowLevelKeyboardProc`; it has not been
/// watched on a real keyboard.
unsafe extern "system" fn hook_procedure(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    if code >= 0 && HOOK.load(Ordering::SeqCst) != 0 {
        // SAFETY: for a code that is not negative the system passes a KBDLLHOOKSTRUCT.
        let event = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if let Some(key) = forwarded_key(event.vkCode, event.scanCode, event.flags.0) {
            HOOK_MATCHED.fetch_add(1, Ordering::Relaxed);
            // SAFETY: a plain query of a virtual key the system just gave.
            let is_held_by_system =
                !key.is_down && unsafe { GetAsyncKeyState(event.vkCode as i32) } < 0;
            let window = HWND(HOOK_WINDOW.load(Ordering::SeqCst) as *mut _);
            if !window.0.is_null() {
                // SAFETY: posting returns at once, and a window that is gone refuses.
                let posted = unsafe {
                    PostMessageW(
                        Some(window),
                        WM_HOOK_KEY,
                        WPARAM(key.code as usize),
                        LPARAM(isize::from(key.is_down)),
                    )
                };
                // A key that could not be handed on is left to the system rather than lost.
                if posted.is_ok() {
                    HOOK_POSTED.fetch_add(1, Ordering::Relaxed);
                    if !is_held_by_system {
                        return LRESULT(1);
                    }
                } else {
                    HOOK_POST_FAILED.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
    // SAFETY: passes the call on with the arguments it came with.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// A cursor made of a host's shape. Dropped on the window's thread, after another cursor
/// was set.
pub struct Cursor(HCURSOR);

impl Cursor {
    pub fn new(pixels: &Pixels) -> Option<Cursor> {
        let (width, height) = (
            i32::try_from(pixels.width).ok()?,
            i32::try_from(pixels.height).ok()?,
        );
        // Where the mask says see-through, the colour must be nothing: Windows would
        // otherwise mix it into the screen.
        let mut colour = pixels.bgra.clone();
        for pixel in colour
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .filter(|pixel| pixel[3] == 0)
        {
            pixel.fill(0);
        }
        let mask = mask(pixels);
        // SAFETY: each bitmap is made of a buffer that holds its rows whole (32 bits a
        // pixel, and one bit a pixel padded to 16), and both are deleted here: the cursor
        // keeps copies.
        unsafe {
            let colour_bitmap = CreateBitmap(width, height, 1, 32, Some(colour.as_ptr().cast()));
            let mask_bitmap = CreateBitmap(width, height, 1, 1, Some(mask.as_ptr().cast()));
            let made = if colour_bitmap.is_invalid() || mask_bitmap.is_invalid() {
                None
            } else {
                let information = ICONINFO {
                    fIcon: false.into(),
                    xHotspot: pixels.hotspot_x,
                    yHotspot: pixels.hotspot_y,
                    hbmMask: mask_bitmap,
                    hbmColor: colour_bitmap,
                };
                CreateIconIndirect(&information).ok()
            };
            let _ = DeleteObject(HGDIOBJ(colour_bitmap.0));
            let _ = DeleteObject(HGDIOBJ(mask_bitmap.0));
            made.map(|icon| Cursor(HCURSOR(icon.0)))
        }
    }

    pub fn handle(&self) -> HCURSOR {
        self.0
    }
}

impl Drop for Cursor {
    fn drop(&mut self) {
        // SAFETY: the cursor this value made, destroyed once.
        let _ = unsafe { DestroyIcon(HICON(self.0 .0)) };
    }
}

/// The `LowLevelHooksTimeout` of the current user, in milliseconds, if one is set. Past it
/// Windows stops calling a hook that was slow to answer.
pub fn low_level_hooks_timeout() -> Option<u32> {
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: the output is a u32 and `size` says so; the strings are NUL-terminated.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Desktop"),
            w!("LowLevelHooksTimeout"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(value)
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Input::{
        MOUSE_MOVE_NOCOALESCE, MOUSE_STATE, RAWKEYBOARD, RAWMOUSE, RAWMOUSE_0, RAWMOUSE_0_0,
        RIM_TYPEHID,
    };

    use super::{
        parse_raw_input, RawInputEvent, RawKey, RawMouse, MOUSE_MOVE_ABSOLUTE, MOUSE_MOVE_RELATIVE,
        RAWINPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
    };

    fn mouse_input(flags: MOUSE_STATE, last_x: i32, last_y: i32, button_flags: u16) -> RAWINPUT {
        let mut input = RAWINPUT::default();
        input.header.dwType = RIM_TYPEMOUSE.0;
        input.data.mouse = RAWMOUSE {
            usFlags: flags,
            Anonymous: RAWMOUSE_0 {
                Anonymous: RAWMOUSE_0_0 {
                    usButtonFlags: button_flags,
                    usButtonData: 0,
                },
            },
            lLastX: last_x,
            lLastY: last_y,
            ..RAWMOUSE::default()
        };
        input
    }

    #[test]
    fn raw_mouse_parses_relative_and_absolute_motion_and_button_flags() {
        let relative = mouse_input(
            MOUSE_STATE(MOUSE_MOVE_RELATIVE.0 | MOUSE_MOVE_NOCOALESCE.0),
            -4,
            7,
            0x0001,
        );
        let parsed = parse_raw_input(&relative);
        assert_eq!(
            parsed,
            Some(RawInputEvent::Mouse(RawMouse {
                is_relative: true,
                last_x: -4,
                last_y: 7,
                button_flags: 0x0001,
            }))
        );
        assert!(matches!(parsed, Some(RawInputEvent::Mouse(m)) if m.has_motion()));

        let click_only = mouse_input(MOUSE_MOVE_RELATIVE, 0, 0, 0x0002);
        let parsed_click = parse_raw_input(&click_only);
        assert_eq!(
            parsed_click,
            Some(RawInputEvent::Mouse(RawMouse {
                is_relative: true,
                last_x: 0,
                last_y: 0,
                button_flags: 0x0002,
            }))
        );
        assert!(matches!(parsed_click, Some(RawInputEvent::Mouse(m)) if !m.has_motion()));

        let absolute = mouse_input(MOUSE_MOVE_ABSOLUTE, 1024, 2048, 0);
        assert_eq!(
            parse_raw_input(&absolute),
            Some(RawInputEvent::Mouse(RawMouse {
                is_relative: false,
                last_x: 1024,
                last_y: 2048,
                button_flags: 0,
            }))
        );
    }

    #[test]
    fn raw_input_distinguishes_keyboard_from_other_hid_devices() {
        let mut keyboard = RAWINPUT::default();
        keyboard.header.dwType = RIM_TYPEKEYBOARD.0;
        keyboard.data.keyboard = RAWKEYBOARD {
            MakeCode: 0x1e,
            Flags: 0,
            VKey: 0x41,
            ..RAWKEYBOARD::default()
        };
        assert_eq!(
            parse_raw_input(&keyboard),
            Some(RawInputEvent::Keyboard(RawKey {
                make: 0x1e,
                flags: 0,
                vkey: 0x41,
            }))
        );

        let mut hid = RAWINPUT::default();
        hid.header.dwType = RIM_TYPEHID.0;
        assert_eq!(parse_raw_input(&hid), None);
    }

    #[test]
    fn raw_keyboard_registration_is_refused_while_hook_is_active_or_owned_by_another_window() {
        use super::can_register_raw_keyboard_state;

        let hwnd_a = 0x1001isize;
        let hwnd_b = 0x2002isize;
        // Free to register when no hook is installed and no other window owns HOOK_WINDOW.
        assert!(can_register_raw_keyboard_state(0, 0, hwnd_a));
        assert!(can_register_raw_keyboard_state(0, hwnd_a, hwnd_a));
        // Refused whenever WH_KEYBOARD_LL is active (even for the same window).
        assert!(!can_register_raw_keyboard_state(0x9999, hwnd_a, hwnd_a));
        assert!(!can_register_raw_keyboard_state(0x9999, hwnd_a, hwnd_b));
        assert!(!can_register_raw_keyboard_state(0x9999, 0, hwnd_b));
        // Refused for another window while hwnd_a owns HOOK_WINDOW (e.g. install in progress).
        assert!(!can_register_raw_keyboard_state(0, hwnd_a, hwnd_b));
    }
}
