//! The app: the windows it shows, the single instance that serves launches, and when it ends.
//!
//! One process serves a channel. It claims the channel's instance (`rdx_app::instance`) or
//! hands its launch to the one that runs, and the instance tells it what to show: the home
//! window when a launch without arguments reaches it, and a session window for each session
//! the app's viewer owner admits for a terminal's `rdx join`. The home window is the GPUI
//! interface's, which this app starts beside itself ([`App::hand_home_over`]) and watches until
//! its window is up; this app has no home window of its own. Where the interface shows none, the
//! person is offered a repair or to quit ([`alert`]). The instance is told how many windows are
//! open and how many show a session that has not ended, and ends the app when nothing keeps it.
//!
//! A guest link opens a window of its own, apart from the owner: one the `rdx` scheme's launch
//! handed to the running app. The scheme's launch never becomes the app, so that the link does
//! not stay on the command line of a process that lives on: where no app runs it starts one
//! that waits for a link, without starting the interface (`--rdx-guest-pending`, which carries
//! none), and hands the link to it ([`hand_over_guest`]). That app ends as one with no window
//! does where no link came within the hand-over's bound. The core reads each link
//! ([`check_guest_link`]), the person is asked where it says so ([`prompt`]), and the guest
//! windows and the prompts count as open windows for as long as they are, a guest window whose
//! session is not over as a running session ([`Shown`]).
//!
//! The instance and the owner call from threads of their own. Each call only posts a message
//! to a window of this thread that exists for that ([`Posts`]), and does nothing else; the
//! windows open, close and raise on this thread.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rdx_app::app::{GuestLinks, SessionWindows};
use rdx_app::args::{Launch, GUEST_PENDING_FLAG};
use rdx_app::instance::{claim, hand_over, AppLifetime, Instance, Served};
use rdx_app::interface_launch::{
    record_repair_failed, start_watched, Failure, Offer, Recovery, Repair, Verdict,
};
use rdx_ops::ops_client::OpsClient;
#[cfg(feature = "agent-mcp")]
use rdx_viewer_core::facade::AgentPill;
use rdx_viewer_core::facade::{
    check_guest_link, guest_error_sentence, PlatformServices, SessionOpening, StartOptions, Target,
};
use windows::core::{w, Error, Result, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, PostMessageW, PostQuitMessage, RegisterClassExW, HWND_MESSAGE,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WNDCLASSEXW,
};
use zeroize::Zeroizing;

use super::alert::{self, Answer};
use super::prompt;
use crate::chrome::settings::anchor_fraction;
use crate::chrome::shown::Shown;
use crate::chrome::words;
use crate::window::win::bridge::debug_line;
use crate::window::win::shell::{self, Closed, Hooks, Options, Shell, Ties};
use crate::window::win::{guest, run_messages, scheme};

const CLASS: PCWSTR = w!("RdxAppControl");
/// The category of the app's own lines in the log.
const LOG: &str = "app";
/// The shell's calls, as messages to the control window.
const WM_OPEN_SESSION: u32 = WM_APP + 0x20;
const WM_CLOSE_SESSION: u32 = WM_APP + 0x21;
const WM_RAISE_HOME: u32 = WM_APP + 0x22;
const WM_END_APP: u32 = WM_APP + 0x23;
const WM_OPEN_GUEST: u32 = WM_APP + 0x24;
const WM_INTERFACE_VERDICT: u32 = WM_APP + 0x25;
/// How long the app waits for its windows to close after the instance said it is over, before
/// the process ends anyway: the instance's end must exit promptly.
const END_WITHIN: Duration = Duration::from_secs(8);
/// What the sentences of a window of the owner's call the host: the owner knows no name.
const UNNAMED_HOST: &str = "this host";

/// How the instance and the owner reach this thread.
#[derive(Default)]
pub struct Posts {
    control: AtomicIsize,
    /// The guest links later launches handed over, until this thread takes them.
    guests: Mutex<VecDeque<Zeroizing<String>>>,
    /// How the interface's launches ended, until this thread takes them.
    verdicts: Mutex<VecDeque<Verdict>>,
}

impl Posts {
    /// Posts `message`; false where it could not be.
    fn post(&self, message: u32, wparam: usize) -> bool {
        let control = self.control.load(Ordering::SeqCst);
        if control == 0 {
            return false;
        }
        // SAFETY: posting returns at once, and a window that is gone refuses.
        unsafe {
            PostMessageW(
                Some(HWND(control as *mut _)),
                message,
                WPARAM(wparam),
                LPARAM(0),
            )
        }
        .is_ok()
    }

    fn guests(&self) -> std::sync::MutexGuard<'_, VecDeque<Zeroizing<String>>> {
        self.guests.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The guest links handed over so far, taken out under the lock and wiped outside it.
    fn take_guests(&self) -> VecDeque<Zeroizing<String>> {
        std::mem::take(&mut *self.guests())
    }

    /// An interface launch's watch ended, on its thread: the verdict goes to this thread, where
    /// the alert and the repair run. Nothing is kept for a window that is gone.
    fn give_verdict(&self, verdict: Verdict) {
        let mut verdicts = self.verdicts.lock().unwrap_or_else(PoisonError::into_inner);
        verdicts.push_back(verdict);
        if !self.post(WM_INTERFACE_VERDICT, 0) {
            verdicts.pop_back();
        }
    }

    fn take_verdicts(&self) -> VecDeque<Verdict> {
        std::mem::take(&mut *self.verdicts.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl GuestLinks for Posts {
    fn open_guest_link(&self, link: Zeroizing<String>) -> bool {
        let mut guests = self.guests();
        guests.push_back(link);
        // Posted under the lock, which posting never waits on, so that this thread cannot take
        // the link before a post that failed takes it back.
        let is_posted = self.post(WM_OPEN_GUEST, 0);
        let unsent = if is_posted { None } else { guests.pop_back() };
        drop(guests);
        // A link nothing will take is wiped here, outside the lock.
        drop(unsent);
        is_posted
    }
}

impl SessionWindows for Posts {
    fn open_session(&self, window: u64) {
        self.post(WM_OPEN_SESSION, window as usize);
    }

    fn close_session(&self, window: u64) {
        self.post(WM_CLOSE_SESSION, window as usize);
    }

    fn raise_home(&self) {
        self.post(WM_RAISE_HOME, 0);
    }
}

impl AppLifetime for Posts {
    fn end(&self) {
        self.post(WM_END_APP, 0);
        // A thread of this thread's busy with a presenter that takes seconds to let go must
        // not keep the process: it ends within a bound whatever the windows are doing.
        let _ = std::thread::Builder::new()
            .name("rdx-app-end".into())
            .spawn(|| {
                std::thread::sleep(END_WITHIN);
                std::process::exit(0);
            });
    }
}

pub struct App {
    me: Weak<App>,
    services: Arc<dyn PlatformServices>,
    /// How the instance reaches this thread, and the guest links it handed over.
    posts: Arc<Posts>,
    instance: RefCell<Option<Instance>>,
    /// An app with no instance is the whole program: it ends with its last window.
    is_standalone: bool,
    is_ending: Cell<bool>,
    /// The message loop was told to end.
    is_loop_ending: Cell<bool>,
    /// A window closed with its session not reporting its end in time.
    is_timed_out: Cell<bool>,
    /// The content size the command line asked for, in points.
    content: Cell<Option<(u32, u32)>>,
    /// A launch of the interface is being watched, or its failure is with the person (the
    /// alert, a repair): one at a time. It counts as an open window ([`App::report`]), so that
    /// nothing ends the app meanwhile, and a later hand-over starts nothing.
    is_recovering: Cell<bool>,
    /// What the person was offered after failed launches, over the life of this process.
    recovery: RefCell<Recovery>,
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

fn register_class() -> Result<()> {
    // SAFETY: a class of this module with this module's procedure.
    unsafe {
        let module = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(control_procedure),
            hInstance: module.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(Error::from_thread());
        }
    }
    Ok(())
}

/// A window with no surface, that only receives what other threads post.
fn make_control() -> Result<HWND> {
    register_class()?;
    // SAFETY: a message-only window of the class above on this thread.
    unsafe {
        let module = GetModuleHandleW(None)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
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
    }
}

fn io_error(error: &io::Error) -> String {
    format!("The RDX app could not start ({}).", error.kind())
}

/// Runs the app for `launch` until it ends. Err is one line for whoever started it. A guest
/// link's launch is [`hand_over_guest`]'s, and never runs the app; the app such a launch
/// starts ([`Launch::GuestPending`]) starts no interface.
pub fn run(launch: Launch, services: Arc<dyn PlatformServices>) -> std::result::Result<(), String> {
    let posts = Arc::new(Posts::default());
    let control = make_control().map_err(|error| error.to_string())?;
    posts.control.store(control.0 as isize, Ordering::SeqCst);
    let app = Rc::new_cyclic(|me| App {
        me: me.clone(),
        services: services.clone(),
        posts: posts.clone(),
        instance: RefCell::new(None),
        is_standalone: false,
        is_ending: Cell::new(false),
        is_loop_ending: Cell::new(false),
        is_timed_out: Cell::new(false),
        content: Cell::new(None),
        is_recovering: Cell::new(false),
        recovery: RefCell::new(Recovery::new()),
    });
    APP.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&app)));
    let claimed = match claim(&launch).map_err(|error| io_error(&error))? {
        Served::HandedOver => return Ok(()),
        Served::Here(claimed) => claimed,
    };
    // The app, and not a launch it handed over, points the scheme at itself.
    scheme::register();
    guest::set_on_closed(windows_changed);
    prompt::set_on_closed(windows_changed);
    let is_home = matches!(launch, Launch::Home);
    let guests: Arc<dyn GuestLinks> = posts.clone();
    let instance = claimed
        .start(launch, services, posts.clone(), posts, Some(guests))
        .map_err(|error| io_error(&error))?;
    *app.instance.borrow_mut() = Some(instance);
    if is_home {
        app.hand_home_over();
    }
    // Told before anything else can end the app. A home window handed to the interface
    // leaves nothing open, and the app ends here where nothing else keeps it.
    app.report();
    run_messages();
    app.finish_all();
    Ok(())
}

/// Runs one session window with no instance around it, the app of the hand forms
/// (`<device>`, `--lan <address>`): it ends with its window.
pub fn run_standalone(
    services: Arc<dyn PlatformServices>,
    open: impl FnOnce(&Rc<App>) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let posts = Arc::new(Posts::default());
    let control = make_control().map_err(|error| error.to_string())?;
    posts.control.store(control.0 as isize, Ordering::SeqCst);
    let app = Rc::new_cyclic(|me| App {
        me: me.clone(),
        services,
        posts,
        instance: RefCell::new(None),
        is_standalone: true,
        is_ending: Cell::new(false),
        is_loop_ending: Cell::new(false),
        is_timed_out: Cell::new(false),
        content: Cell::new(None),
        is_recovering: Cell::new(false),
        recovery: RefCell::new(Recovery::new()),
    });
    APP.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&app)));
    let opened = open(&app);
    if opened.is_ok() && !shell::all().is_empty() {
        run_messages();
    }
    app.finish_all();
    opened.and_then(|()| app.timed_out())
}

/// A guest link's launch, which never becomes the app: it hands the link to the channel's
/// running app, which it starts where none runs, and ends, so that the link is on the command
/// line of no process that lives on. Where the link could not be handed on, the person is told
/// so in a question of this process's own, which it ends with. The wait for the hand-over
/// blocks this thread before this process has any window, and nothing else of it runs
/// meanwhile; the question opens only after it. Err is one line for whoever started it.
pub fn hand_over_guest(launch: Launch) -> std::result::Result<(), String> {
    let handed = hand_over(&launch, start_app);
    // Nothing more is done with the link: it is wiped here.
    drop(launch);
    let Err(error) = handed else {
        return Ok(());
    };
    prompt::set_on_closed(end_with_the_prompts);
    prompt::refuse(words::LINK_OPENS_NOTHING);
    if prompt::count() > 0 {
        run_messages();
    }
    Err(error.to_string())
}

/// A question of a guest link's launch is gone: the launch ends with the last.
fn end_with_the_prompts() {
    if prompt::count() == 0 {
        // SAFETY: ends this thread's message loop.
        unsafe { PostQuitMessage(0) };
    }
}

/// Starts this executable again as the app that waits for a guest link
/// (`--rdx-guest-pending`, with no link), with no handle of this process, for a guest link's
/// launch that found no app running: the new process becomes the app, and the launch hands it
/// the link. It leaves this process's job where the job lets it, so that it lives on after
/// this process ends.
fn start_app() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let path: Vec<u16> = exe.as_os_str().encode_wide().collect();
    // A path the command line cannot quote whole; no Windows file name holds a quote.
    if path.is_empty() || path.contains(&u16::from(b'"')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the app's own path cannot be started",
        ));
    }
    let breaking_away = start_with(&path, CREATE_BREAKAWAY_FROM_JOB);
    let started = match breaking_away {
        Err(error) if error.code() == E_ACCESSDENIED => {
            start_with(&path, PROCESS_CREATION_FLAGS(0))
        }
        started => started,
    };
    let info = started.map_err(io::Error::from)?;
    // SAFETY: the handles CreateProcessW gave this process, closed once each.
    unsafe {
        let _ = CloseHandle(info.hThread);
        let _ = CloseHandle(info.hProcess);
    }
    Ok(())
}

/// `CreateProcessW` for the executable at `path` with nothing on its command line but its own
/// name and `--rdx-guest-pending`, inheriting no handle.
fn start_with(path: &[u16], flags: PROCESS_CREATION_FLAGS) -> Result<PROCESS_INFORMATION> {
    let application: Vec<u16> = path.iter().copied().chain([0]).collect();
    let quote = u16::from(b'"');
    let flag = format!(" {GUEST_PENDING_FLAG}");
    let mut line: Vec<u16> = [quote]
        .into_iter()
        .chain(path.iter().copied())
        .chain([quote])
        .chain(flag.encode_utf16())
        .chain([0])
        .collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: nul-terminated strings and structs that live for the call; the command line is
    // a buffer of this function's own, which the call may write to.
    unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )?;
    }
    Ok(info)
}

impl App {
    /// The content size the command line asked for, in points.
    pub fn set_content(&self, content: Option<(u32, u32)>) {
        self.content.set(content);
    }

    fn hooks(&self) -> Weak<dyn Hooks> {
        let me: Weak<App> = self.me.clone();
        me
    }

    /// The viewer's saved choices, or what a computer that never saved one has.
    fn saved(&self) -> rdx_viewer_core::facade::ViewerSettings {
        crate::chrome::settings::saved(self.services.settings_root())
    }

    /// The options of a window for a session, from the saved choices. `host` is the host's
    /// name where the window knows one.
    pub fn options(&self, host: Option<&str>, ties: Ties, at: Option<(i32, i32)>) -> Options {
        let saved = self.saved();
        Options {
            name: host.unwrap_or(UNNAMED_HOST).to_owned(),
            title: words::session_title(host),
            content: self
                .content
                .get()
                .unwrap_or((saved.window_width, saved.window_height)),
            has_system_shortcuts: saved.system_shortcuts,
            is_opening_fullscreen: saved.session_window == SessionOpening::Fullscreen,
            cursor_mode: saved.cursor_mode,
            is_modifier_swap_on: saved.modifier_swap,
            is_media_inside_tailscale: saved.media_inside_tailscale,
            is_showing_statistics: saved.show_statistics,
            pill_anchor: anchor_fraction(saved.pill_anchor),
            frame_rate_cap: saved.frame_rate_cap,
            codec: saved.codec,
            settings_root: self.services.settings_root(),
            has_clipboard_service: self.services.clipboard().is_some(),
            at,
            ties,
            hooks: Some(self.hooks()),
        }
    }

    /// Tells the instance how many windows are open and how many show a session that has not
    /// ended. A guest window and a guest link's prompt are open windows, which keep the app.
    pub fn report(&self) {
        let shells = shell::all();
        let shown = Shown {
            sessions: shells.len(),
            running_sessions: shells.iter().filter(|shell| shell.is_running()).count(),
            guests: guest::count(),
            running_guests: guest::running(),
            prompts: prompt::count(),
        };
        let (open, running) = shown.counts();
        let open = open.saturating_add(u32::from(self.is_recovering.get()));
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.windows(open, running);
        }
    }

    // The home window.

    /// The home window is the GPUI interface's: a launch of it, and a later one handed to this
    /// app, start the interface that sits beside this app (`rdx_app::interface_launch`), whose
    /// own launch raises the copy that runs, and watch it until its window is up. The app
    /// counts the watch as an open window, so that it is not ended before the verdict; a
    /// session window keeps it as before. A later hand-over while a watch, the alert or a
    /// repair is under way starts nothing: the interface is not started twice, nor the alert
    /// shown twice.
    ///
    /// Where no interface is there, it did not start or it ended before its window, the person
    /// is told once and offered a repair ([`App::recover`]); the interface has an updater of its
    /// own.
    fn hand_home_over(&self) {
        if self.is_ending.get() {
            return;
        }
        if self.is_recovering.replace(true) {
            debug_line(LOG, "the interface is already being started");
            return;
        }
        // Tell the instance before entering any modal alert or repair loop so a closing
        // owner cannot see open == 0 and end the process out from under the dialog.
        self.report();
        if let Err(failure) = self.start_interface(None) {
            self.recover(failure);
        }
        self.report();
    }

    /// Starts the interface and its watch, whose verdict comes to this thread as a message.
    /// Err is how the launch failed at once, which the start has already recorded.
    fn start_interface(&self, repair: Option<Repair>) -> std::result::Result<(), Failure> {
        let posts = self.posts.clone();
        start_watched(repair, move |verdict| posts.give_verdict(verdict)).map_err(|reason| {
            debug_line(LOG, &format!("the interface was not started: {reason}"));
            reason.failure()
        })
    }

    /// The interface's watches that ended since: a window that opened (or one not confirmed)
    /// ends the watch, and one that failed goes to the person.
    fn interface_verdicts(&self) {
        for verdict in self.posts.take_verdicts() {
            if self.is_ending.get() {
                self.end_recovery();
                return;
            }
            match verdict {
                Verdict::Opened | Verdict::Unconfirmed => self.end_recovery(),
                Verdict::Failed(failure) => self.recover(failure),
            }
        }
    }

    /// A launch failed with `failure`: the alert the recovery rule allows, with Repair (which
    /// reinstalls the app, with progress, and then starts the interface again) and Quit. A
    /// repair that did not go through, or an interface that fails at once after one, comes back
    /// to the alert; the rule gives up after the second. Where Repair started the interface
    /// again, its verdict comes later and ends or continues this.
    fn recover(&self, mut failure: Failure) {
        loop {
            if self.is_ending.get() {
                break;
            }
            if self.recovery.borrow().on_failure() == Offer::GiveUp {
                debug_line(LOG, "the interface failed again; the app gives up");
                break;
            }
            match alert::ask() {
                Some(Answer::Repair) => {
                    if self.is_ending.get() {
                        break;
                    }
                    self.recovery.borrow_mut().on_repair();
                }
                Some(Answer::Quit) => break,
                None => {
                    debug_line(LOG, "the alert could not be shown");
                    break;
                }
            }
            if self.repair() {
                if self.is_ending.get() {
                    break;
                }
                match self.start_interface(Some(Repair::Done)) {
                    Ok(()) => return,
                    Err(next) => failure = next,
                }
            } else {
                if self.is_ending.get() {
                    break;
                }
                if let Err(error) = record_repair_failed(failure) {
                    debug_line(
                        LOG,
                        &format!("the failed repair was not recorded ({:?})", error.kind()),
                    );
                }
            }
        }
        self.end_recovery();
    }

    /// Reinstalls the app the bundled `rdx` pins, behind a progress card, and says whether it
    /// went through. The work is on a thread of its own: the card's message loop keeps this
    /// thread answering. Nothing `rdx` said is shown.
    fn repair(&self) -> bool {
        let is_done = Arc::new(AtomicBool::new(false));
        let worker = {
            let is_done = is_done.clone();
            std::thread::Builder::new()
                .name("rdx-app-repair".into())
                .spawn(move || {
                    let is_repaired = OpsClient::new().repair_app(Some(std::process::id()));
                    is_done.store(true, Ordering::Release);
                    is_repaired
                })
        };
        let Ok(worker) = worker else {
            return false;
        };
        if !alert::progress(&is_done, &self.is_ending) {
            debug_line(LOG, "the repair's progress could not be shown");
        }
        if self.is_ending.get() {
            // `WM_END_APP` arrived during the nested modal loop: do not block shutdown waiting
            // for the detached repair worker to finish.
            return false;
        }
        worker.join().unwrap_or(false)
    }

    /// The launch is settled, however it ended: the app is counted by its windows again.
    fn end_recovery(&self) {
        self.is_recovering.set(false);
        self.report();
    }

    // Sessions.

    fn find_owned(&self, window: u64) -> Option<Rc<Shell>> {
        shell::all()
            .into_iter()
            .find(|shell| shell.ties().owner_window == Some(window))
    }

    /// The owner admitted a session for `window`: a window for it, or where one is open, the
    /// next attempt in it.
    fn open_owned(&self, window: u64) {
        let previous = self.find_owned(window);
        let at = previous.as_ref().and_then(|shell| shell.position());
        let ties = Ties {
            owner_window: Some(window),
            ..Ties::default()
        };
        let options = self.options(None, ties, at);
        let media_inside_tailscale = options.is_media_inside_tailscale;
        let Ok(opened) = Shell::open(options) else {
            if let Some(instance) = self.instance.borrow().as_ref() {
                instance.window_closed(window);
            }
            return;
        };
        let start = StartOptions {
            media_inside_tailscale,
            codec: opened.asked_codec(),
            audio: true,
            ..StartOptions::default()
        };
        // The window it replaces goes; its number lives on in the new one, so its end tells
        // the owner nothing.
        if let Some(previous) = previous {
            previous.mark_replaced();
            previous.finish();
        }
        let session = self
            .instance
            .borrow()
            .as_ref()
            .and_then(|instance| instance.attach(window, start, opened.events()));
        match session {
            Some(session) => {
                if opened.adopt(session).is_err() {
                    opened.finish();
                } else {
                    #[cfg(feature = "agent-mcp")]
                    self.offer_to_agent(window, &opened);
                }
            }
            // The attempt ended, or the window was closed meanwhile.
            None => opened.finish(),
        }
        self.report();
    }

    /// Offers the window's presenter to the headed agent once the window took its session,
    /// and shows the agent that drove the window's earlier attempt, which goes on with this
    /// one.
    #[cfg(feature = "agent-mcp")]
    fn offer_to_agent(&self, window: u64, shell: &Shell) {
        let Some(port) = shell.agent_port() else {
            return;
        };
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.agent_window(window, port);
        }
        shell.agent_changed();
    }

    fn close_owned(&self, window: u64) {
        if let Some(shell) = self.find_owned(window) {
            // The owner asked for this: it needs no notice of the window's end.
            shell.mark_replaced();
            shell.finish();
        }
    }

    /// Opens a window and starts the session in it.
    pub fn open_with(
        &self,
        name: &str,
        ties: Ties,
        at: Option<(i32, i32)>,
        target: Target,
        mut options: StartOptions,
    ) -> std::result::Result<(), String> {
        let mut shell_options = self.options(Some(name), ties, at);
        // Merge the saved / fail-closed setting with the command-line flag so the started
        // session always honours the route the pill displays.
        let inside = shell_options.is_media_inside_tailscale || options.media_inside_tailscale;
        shell_options.is_media_inside_tailscale = inside;
        options.media_inside_tailscale = inside;
        let opened = Shell::open(shell_options).map_err(|error| error.to_string())?;
        let started = opened.start(target, options, self.services.clone());
        if started.is_err() {
            opened.finish();
        }
        self.report();
        started.map_err(|error| error.to_string())
    }

    // Guest links.

    /// Opens a guest window for `link` (the scheme's, a launch's handed over, or the text the
    /// person pasted, exactly as it came) if the core reads it as a guest link and, where the
    /// core says to ask, the person chose to connect; otherwise says why, in the core's
    /// sentence. The link is read once to be asked about and once to be opened, and kept
    /// only by the question in between.
    fn open_guest_link(&self, link: Zeroizing<String>) {
        if self.is_ending.get() {
            return;
        }
        // The core wipes the copy it is given.
        let check = match check_guest_link(String::clone(&link)) {
            Ok(check) => check,
            Err(error) => {
                prompt::refuse(&guest_error_sentence(error));
                self.report();
                return;
            }
        };
        if !check.needs_confirmation {
            self.open_guest_window(link, &check.host);
            return;
        }
        let me = self.me.clone();
        let host = check.host;
        let answered = move |is_connect: bool| {
            if let (true, Some(app)) = (is_connect, me.upgrade()) {
                app.open_guest_window(link, &host);
            }
        };
        prompt::confirm(
            &check.question,
            &check.connect_title,
            &check.cancel_title,
            Box::new(answered),
        );
        self.report();
    }

    fn open_guest_window(&self, link: Zeroizing<String>, host: &str) {
        // The app may have begun to end while the question was up.
        if self.is_ending.get() {
            return;
        }
        if let Err(error) = guest::open(link, host) {
            prompt::refuse(&guest_error_sentence(error));
        }
        self.report();
    }

    /// The guest links later launches handed to the running app. Each keeps the app until the
    /// instance is told it was taken, after the report of the window or question it opened,
    /// so that the instance never sees the app with neither.
    fn open_handed_guests(&self) {
        for link in self.posts.take_guests() {
            self.open_guest_link(link);
            if let Some(instance) = self.instance.borrow().as_ref() {
                instance.guest_taken();
            }
        }
    }

    // The end.

    /// Closes every window. A guest window disconnects its session as it is asked to close.
    fn finish_all(&self) {
        prompt::close_all();
        guest::close_all();
        for shell in shell::all() {
            shell.mark_replaced();
            shell.finish();
        }
        shell::forget();
    }

    fn end(&self) {
        if self.is_ending.replace(true) {
            return;
        }
        self.finish_all();
        self.end_loop_once_guests_gone();
    }

    /// Ends the message loop of an app that is ending once no guest window is left: each
    /// disconnects its session as it closes and goes once the session said it ended, or after
    /// the bound its close has, as the macOS app waits for its guest windows. The instance's
    /// end bounds it all ([`END_WITHIN`]).
    fn end_loop_once_guests_gone(&self) {
        if self.is_ending.get() && guest::count() == 0 && !self.is_loop_ending.replace(true) {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
        }
    }

    /// The first session that did not report its end within the bound, as a line for whoever
    /// started the app.
    fn timed_out(&self) -> std::result::Result<(), String> {
        if self.is_timed_out.get() {
            return Err(
                "The session did not report its end within 5 seconds; quitting anyway.".to_owned(),
            );
        }
        Ok(())
    }
}

impl Hooks for App {
    fn closed(&self, closed: Closed) {
        if let (Some(window), Some(instance)) =
            (closed.owner_window, self.instance.borrow().as_ref())
        {
            instance.window_closed(window);
        }
        if closed.is_timed_out {
            self.is_timed_out.set(true);
        }
        self.report();
        if self.is_standalone && shell::all().is_empty() && !self.is_ending.get() {
            self.is_ending.set(true);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
        }
    }

    fn changed(&self) {
        self.report();
    }

    fn retry(&self, shell: &Rc<Shell>) {
        let Some(retry) = shell.ties().retry.clone() else {
            return;
        };
        let at = shell.position();
        let ties = shell.ties().clone();
        // The new window opens first: with the old one gone and no other open, the hand form
        // would quit and an instance would see no windows and end for good. A window that
        // could not open leaves the old one, which still says why and can be tried again.
        let is_open = self
            .open_with(shell.name(), ties, at, retry.target, retry.options)
            .is_ok();
        if is_open {
            shell.mark_replaced();
            shell.finish();
        }
    }

    fn quit(&self) {
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.quit();
        }
    }

    #[cfg(feature = "agent-mcp")]
    fn mark_local_input(&self, owner_window: u64) {
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.mark_local_input(owner_window);
        }
    }

    #[cfg(feature = "agent-mcp")]
    fn agent(&self, owner_window: u64) -> Option<AgentPill> {
        self.instance.borrow().as_ref()?.agent(owner_window)
    }

    #[cfg(feature = "agent-mcp")]
    fn agent_control(&self, owner_window: u64, shown: AgentPill) {
        if let Some(instance) = self.instance.borrow().as_ref() {
            match shown {
                AgentPill::Paused => instance.resume_agent(owner_window),
                AgentPill::Controlling => instance.stop_agent(owner_window),
            }
        }
    }
}

/// A guest window's session is over, or a guest window or a prompt is gone: the instance is
/// told what is left, and an app that is ending ends its loop once no guest window is left.
fn windows_changed() {
    if let Some(app) = APP.with(|slot| slot.borrow().clone()) {
        app.report();
        app.end_loop_once_guests_gone();
    }
}

unsafe extern "system" fn control_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let app = APP.with(|slot| slot.borrow().clone());
        if let Some(app) = app {
            let window = wparam.0 as u64;
            match msg {
                WM_OPEN_SESSION => {
                    app.open_owned(window);
                    return Some(LRESULT(0));
                }
                WM_OPEN_GUEST => {
                    app.open_handed_guests();
                    return Some(LRESULT(0));
                }
                WM_CLOSE_SESSION => {
                    app.close_owned(window);
                    return Some(LRESULT(0));
                }
                WM_RAISE_HOME => {
                    app.hand_home_over();
                    return Some(LRESULT(0));
                }
                WM_INTERFACE_VERDICT => {
                    app.interface_verdicts();
                    return Some(LRESULT(0));
                }
                WM_END_APP => {
                    app.end();
                    return Some(LRESULT(0));
                }
                _ => {}
            }
        }
        None
    }));
    match handled {
        Ok(Some(result)) => return result,
        Ok(None) => {}
        Err(_) => {
            // A panic must not unwind across `extern "system"`, and must not leave a
            // global `WH_KEYBOARD_LL` hook installed before aborting the process.
            crate::input::win::remove_hook();
            std::process::exit(101);
        }
    }
    // SAFETY: the default handling of this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
