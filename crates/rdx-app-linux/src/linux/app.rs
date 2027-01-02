//! The app: its session windows, the channel's single instance that serves a terminal's join,
//! and when it ends. It follows the Windows app (`crates/rdx-app-windows/src/chrome/win/app.rs`):
//! the home window is the GPUI interface's, which the app starts beside itself
//! ([`App::hand_home_over`]); the app has no home window of its own.
//!
//! The instance and the owner call from threads of their own. Each call only posts to GTK's
//! thread ([`super::inbox::on_main_thread`]); windows open, close and end there.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use rdx_app::app::SessionWindows;
use rdx_app::args::Launch;
use rdx_app::instance::{AppLifetime, Claimed, Instance};
use rdx_app::interface_launch::{self, Failure, Offer, Recovery, Repair, Verdict};
use rdx_app_chrome::shown::Shown;
use rdx_ops::ops_client::OpsClient;
use rdx_viewer_core::facade::{
    decodable_codec, PlatformServices, SessionOpening, Settings, StartOptions, Target,
    ViewerSettings,
};

use super::inbox::{self, on_main_thread};
use super::launch_alert::{self, Answer};
use super::window::{Closed, Hooks, Options, Retry, SessionWindow};
use crate::decode::VideoDecoder;

/// How long the app waits for its windows to close after the instance said it is over, before
/// the process ends anyway: the instance's end must exit promptly.
const END_WITHIN: Duration = Duration::from_secs(8);

/// How the instance and the owner reach GTK's thread.
pub struct Posts;

impl SessionWindows for Posts {
    fn open_session(&self, window: u64) {
        on_main_thread(move || with_app(|app| app.open_owned(window)));
    }

    fn close_session(&self, window: u64) {
        on_main_thread(move || with_app(|app| app.close_owned(window)));
    }

    fn raise_home(&self) {
        on_main_thread(|| with_app(|app| app.hand_home_over()));
    }
}

impl AppLifetime for Posts {
    fn end(&self) {
        on_main_thread(|| with_app(|app| app.end()));
        // A window busy letting go of its presenter must not keep the process.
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
    instance: RefCell<Option<Instance>>,
    main_loop: glib::MainLoop,
    /// An app with no instance is the whole program: it ends with its last window.
    is_standalone: bool,
    is_ending: Cell<bool>,
    /// A window closed with its session not reporting its end in time.
    is_timed_out: Cell<bool>,
    /// The content size the command line asked for, in points.
    content: Cell<Option<(u32, u32)>>,
    prints_stats: Cell<bool>,
    /// A launch of the interface is being watched, or its alert or repair is up: the instance
    /// hears of this app's windows only when it ends, so that the app does not end under it.
    is_launching: Cell<bool>,
    /// What the launch alert offers next, over this process's launches.
    recovery: RefCell<Recovery>,
    /// The alert, or the repair's progress window, while one is up.
    launch_window: RefCell<Option<gtk::Window>>,
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

fn with_app(call: impl FnOnce(&Rc<App>)) {
    let app = APP.with(|slot| slot.borrow().clone());
    if let Some(app) = app {
        call(&app);
    }
}

fn new_app(services: Arc<dyn PlatformServices>, is_standalone: bool) -> Rc<App> {
    let app = Rc::new_cyclic(|me| App {
        me: me.clone(),
        services,
        instance: RefCell::new(None),
        main_loop: glib::MainLoop::new(None, false),
        is_standalone,
        is_ending: Cell::new(false),
        is_timed_out: Cell::new(false),
        content: Cell::new(None),
        prints_stats: Cell::new(false),
        is_launching: Cell::new(false),
        recovery: RefCell::new(Recovery::new()),
        launch_window: RefCell::new(None),
    });
    APP.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&app)));
    app
}

/// Runs the app as the channel's instance, which `claimed` holds, for `launch` until the
/// instance ends it. Err is one line for whoever started it.
pub fn run(
    claimed: Claimed,
    launch: &Launch,
    services: Arc<dyn PlatformServices>,
) -> Result<(), String> {
    let posts = Arc::new(Posts);
    let app = new_app(Arc::clone(&services), false);
    let is_home = matches!(launch, Launch::Home);
    // Before the instance starts, so that a SIGTERM while it does is Quit too, taken once the
    // main loop runs, rather than the end of the process with nothing told.
    quit_on_terminate();
    let instance = claimed
        // This shell has no guest window yet, so a guest link handed to it is refused.
        .start(launch.clone(), services, posts.clone(), posts, None)
        .map_err(|error| format!("The RDX app could not start ({}).", error.kind()))?;
    *app.instance.borrow_mut() = Some(instance);
    if is_home {
        app.hand_home_over();
    }
    // Told before anything else can end the app: a bootstrap that fails meanwhile must find
    // the interface started (a launch still watched tells it when it ends). A home window
    // handed to the interface leaves nothing open here, and the app ends where nothing else
    // keeps it.
    app.report();
    app.main_loop.run();
    app.finish_all();
    Ok(())
}

/// Runs one session window with no instance around it, the app of the hand forms: it ends
/// with its window.
pub fn run_standalone(
    services: Arc<dyn PlatformServices>,
    open: impl FnOnce(&Rc<App>) -> Result<(), String>,
) -> Result<(), String> {
    let app = new_app(services, true);
    quit_on_terminate();
    let opened = open(&app);
    if opened.is_ok() && !inbox::all().is_empty() {
        app.main_loop.run();
    }
    app.finish_all();
    opened.and_then(|()| app.timed_out())
}

/// The status of a process a second SIGTERM ended, as a signal's own end would say it.
const TERMINATED: i32 = 128 + libc::SIGTERM;

/// SIGTERM is Quit, as on macOS: `rdx update` sends it to an older app it is about to remove,
/// and a session open in it ends as Quit ends it, not with the process. A second SIGTERM,
/// while Quit drains, ends the process at once.
fn quit_on_terminate() {
    let mut is_quitting = false;
    glib::unix_signal_add_local(libc::SIGTERM, move || {
        if std::mem::replace(&mut is_quitting, true) {
            std::process::exit(TERMINATED);
        }
        with_app(|app| app.quit());
        glib::ControlFlow::Continue
    });
}

/// The viewer's saved choices, or what a computer that never saved one has.
fn saved(root: Option<String>) -> ViewerSettings {
    match root {
        Some(root) => Settings::load(root).get(),
        None => rdx_devices::settings::ViewerSettings::unreadable().into(),
    }
}

impl App {
    pub fn set_content(&self, content: Option<(u32, u32)>) {
        self.content.set(content);
    }

    pub fn set_prints_stats(&self, prints_stats: bool) {
        self.prints_stats.set(prints_stats);
    }

    fn hooks(&self) -> Weak<dyn Hooks> {
        let me: Weak<App> = self.me.clone();
        me
    }

    fn options(
        &self,
        host: Option<&str>,
        display_target: String,
        owner_window: Option<u64>,
    ) -> Options {
        let settings_root = self.services.settings_root();
        let saved = saved(settings_root.clone());
        Options {
            name: host.unwrap_or(rdx_words::app::ADMITTED_HOST).to_owned(),
            title: rdx_app_chrome::words::session_title(host),
            content: self
                .content
                .get()
                .unwrap_or((saved.window_width, saved.window_height)),
            cursor_mode: saved.cursor_mode,
            is_modifier_swap_on: saved.modifier_swap,
            is_media_inside_tailscale: saved.media_inside_tailscale,
            prints_stats: self.prints_stats.get(),
            display_target,
            owner_window,
            hooks: self.hooks(),
            settings_root,
            is_showing_statistics: saved.show_statistics,
            frame_rate_cap: saved.frame_rate_cap,
            codec: saved.codec,
            has_clipboard_service: self.services.clipboard().is_some()
                && linux_clipboard_available(),
            is_system_shortcuts_on: saved.system_shortcuts,
            is_opening_fullscreen: saved.session_window == SessionOpening::Fullscreen,
        }
    }

    /// Tells the instance how many windows are open and how many show a session that has not
    /// ended. While a launch of the interface is under way (watched, alerted or repaired) it
    /// counts as one more open window, so an app nothing else keeps does not end before the
    /// verdict or under the alert, and a session window's report still goes through
    /// ([`App::finish_launch`] reports again when the launch has ended).
    fn report(&self) {
        let windows = inbox::all();
        let shown = Shown {
            sessions: windows.len(),
            running_sessions: windows.iter().filter(|window| window.is_running()).count(),
            ..Shown::default()
        };
        let (open, running) = shown.counts();
        let open = open.saturating_add(u32::from(self.is_launching.get()));
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.windows(open, running);
        }
    }

    // The home window.

    /// The home window is the GPUI interface's: a launch of it, and a later one handed to this
    /// app, start the interface that sits beside this app (`rdx_app::interface_launch`), whose
    /// own launch raises the copy that runs. The launch is watched until the interface's window
    /// opens; until the launch has ended it counts to the instance as one more open window, so
    /// that an app nothing else keeps ends with the interface started, and not before; a
    /// session window keeps it as before and its reports go through. This shell has no updater of its own to stop: the interface
    /// has one.
    ///
    /// Where no interface is there, it did not start or it ended before its window, the app
    /// offers the alert ([`App::failed`]). One launch at a time: a launch handed to the app
    /// while one is watched, or its alert or repair is up, only brings that window forward.
    fn hand_home_over(&self) {
        if self.is_launching.replace(true) {
            if let Some(window) = self.launch_window.borrow().as_ref() {
                window.present();
            }
            return;
        }
        self.report();
        self.start_interface(None);
    }

    /// Starts the interface and watches it; `repair` is the repair just run, if one was.
    fn start_interface(&self, repair: Option<Repair>) {
        let started = interface_launch::start_watched(repair, |verdict| {
            on_main_thread(move || with_app(|app| app.launched(verdict)));
        });
        if let Err(reason) = started {
            super::syslog(
                libc::LOG_NOTICE,
                "app",
                &format!("the interface was not started: {reason}"),
            );
            self.failed(reason.failure());
        }
    }

    /// The watch of a launch ended.
    fn launched(&self, verdict: Verdict) {
        match verdict {
            Verdict::Opened | Verdict::Unconfirmed => self.finish_launch(),
            Verdict::Failed(failure) => self.failed(failure),
        }
    }

    /// The launch failed, or the repair after it did not help: the alert where the rule
    /// offers it, and otherwise one log line and the end of the launch.
    fn failed(&self, failure: Failure) {
        let offer = self.recovery.borrow().on_failure();
        match offer {
            Offer::Alert => self.show_alert(failure),
            Offer::GiveUp => {
                super::syslog(
                    libc::LOG_NOTICE,
                    "app",
                    &format!("the interface did not open after a repair ({failure:?})"),
                );
                self.finish_launch();
            }
        }
    }

    fn show_alert(&self, failure: Failure) {
        let me = self.me.clone();
        let alert = launch_alert::alert(move |answer| {
            let Some(app) = me.upgrade() else {
                return;
            };
            app.launch_window.borrow_mut().take();
            match answer {
                Answer::Repair => app.repair(failure),
                Answer::Quit => app.finish_launch(),
            }
        });
        alert.present();
        *self.launch_window.borrow_mut() = Some(alert.upcast());
    }

    /// Asks the bundled `rdx` to repair the app, on a thread of its own, with a progress
    /// window up meanwhile.
    fn repair(&self, failure: Failure) {
        self.recovery.borrow_mut().on_repair();
        let progress = launch_alert::progress();
        progress.present();
        *self.launch_window.borrow_mut() = Some(progress);
        let asked = std::thread::Builder::new()
            .name("rdx-app-repair".into())
            .spawn(move || {
                let is_repaired = OpsClient::new().repair_app(Some(std::process::id()));
                on_main_thread(move || with_app(|app| app.repaired(is_repaired, failure)));
            });
        if asked.is_err() {
            self.repaired(false, failure);
        }
    }

    /// The repair answered: one that went through starts the interface again, and one that did
    /// not is recorded and brings the alert back as the rule allows.
    fn repaired(&self, is_repaired: bool, failure: Failure) {
        if let Some(progress) = self.launch_window.borrow_mut().take() {
            progress.destroy();
        }
        if is_repaired {
            self.start_interface(Some(Repair::Done));
            return;
        }
        if let Err(error) = interface_launch::record_repair_failed(failure) {
            super::syslog(
                libc::LOG_NOTICE,
                "app",
                &format!(
                    "the failed repair could not be recorded ({:?})",
                    error.kind()
                ),
            );
        }
        self.failed(failure);
    }

    /// The launch is over: the instance hears of the windows this app holds, and where none is
    /// open the app ends.
    fn finish_launch(&self) {
        self.is_launching.set(false);
        self.report();
    }

    fn find_owned(&self, window: u64) -> Option<Rc<SessionWindow>> {
        inbox::all()
            .into_iter()
            .find(|opened| opened.owner_window() == Some(window))
    }

    /// The owner admitted a session for `window`: a window for it, or where one is open, the
    /// next attempt in a new one in its place.
    fn open_owned(&self, window: u64) {
        let previous = self.find_owned(window);
        let options = self.options(None, String::new(), Some(window));
        let media_inside_tailscale = options.is_media_inside_tailscale;
        let saved_codec = options.codec;
        let decoder = super::open_decoder();
        let opened = SessionWindow::open(options, decoder, rdx_words::app::NO_VIDEO_DECODER);
        let Ok(opened) = opened else {
            self.tell_closed(window);
            return;
        };
        // The window it replaces goes; its number lives on in the new one, so its end tells
        // the owner nothing.
        if let Some(previous) = previous {
            previous.mark_replaced();
            previous.finish(false);
        }
        if !opened.has_decoder() {
            // The window says what to install, and the owner's session ends now.
            self.tell_closed(window);
            opened.mark_replaced();
            self.report();
            return;
        }
        let start = StartOptions {
            media_inside_tailscale,
            audio: true,
            codec: decodable_codec(saved_codec, opened.decoders()),
            ..StartOptions::default()
        };
        let session = self
            .instance
            .borrow()
            .as_ref()
            .and_then(|instance| instance.attach(window, start, opened.events()));
        match session {
            Some(session) => {
                if opened.adopt(session).is_err() {
                    opened.finish(false);
                } else {
                    if let Some(instance) = self.instance.borrow().as_ref() {
                        instance.watch_agent_changes(window, opened.agent_change_notifier());
                    }
                    opened.agent_changed();
                }
            }
            // The attempt ended, or the window was closed meanwhile.
            None => opened.finish(false),
        }
        self.report();
    }

    fn tell_closed(&self, window: u64) {
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.window_closed(window);
        }
    }

    fn close_owned(&self, window: u64) {
        if let Some(opened) = self.find_owned(window) {
            // The owner asked for this: it needs no notice of the window's end.
            opened.mark_replaced();
            opened.finish(false);
        }
    }

    /// Opens a window and starts the session in it, for the hand forms.
    pub fn open_with(
        &self,
        name: &str,
        display_target: String,
        target: Target,
        options: StartOptions,
        decoder: Box<dyn VideoDecoder>,
    ) -> Result<(), String> {
        let mut window_options = self.options(Some(name), display_target, None);
        // Keep the caller's command-line baseline in `Retry` so toggles saved in the pill
        // apply on retry while merging the current saved/fail-closed setting into this attempt.
        let retry_options = options.clone();
        let saved_codec = window_options.codec;
        let mut start_options = options;
        let inside =
            window_options.is_media_inside_tailscale || start_options.media_inside_tailscale;
        window_options.is_media_inside_tailscale = inside;
        start_options.media_inside_tailscale = inside;
        let opened = SessionWindow::open(
            window_options,
            Some(decoder),
            rdx_words::app::NO_VIDEO_DECODER,
        )?;
        if start_options.codec.is_none() {
            start_options.codec = decodable_codec(saved_codec, opened.decoders());
        }
        opened.set_retry(Retry {
            target: target.clone(),
            options: retry_options,
        });
        let started = opened.start(target, start_options, Arc::clone(&self.services));
        if started.is_err() {
            opened.finish(false);
        }
        self.report();
        started
    }

    /// Closes every window.
    fn finish_all(&self) {
        for opened in inbox::all() {
            opened.mark_replaced();
            opened.finish(false);
        }
    }

    fn end(&self) {
        if self.is_ending.replace(true) {
            return;
        }
        self.finish_all();
        self.main_loop.quit();
    }

    /// The instance drains its owner's sessions and then ends the app (`AppLifetime::end`); the
    /// app of a hand form has no instance and ends with its window.
    fn quit(&self) {
        match self.instance.borrow().as_ref() {
            Some(instance) => instance.quit(),
            None => self.end(),
        }
    }

    /// The first session that did not report its end within the bound, as a line for whoever
    /// started the app.
    fn timed_out(&self) -> Result<(), String> {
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
        if self.is_standalone && inbox::all().is_empty() && !self.is_ending.replace(true) {
            self.main_loop.quit();
        }
    }

    fn changed(&self) {
        self.report();
    }

    fn retry(&self, window: u64) {
        let Some(previous) = inbox::all()
            .into_iter()
            .find(|opened| opened.number() == window)
        else {
            return;
        };
        let Some((name, display_target, retry)) = previous.retry_spec() else {
            return;
        };
        let Some(decoder) = super::open_decoder() else {
            return;
        };
        // The new window opens first, so an app with no other window does not end between.
        let _ = self.open_with(&name, display_target, retry.target, retry.options, decoder);
        previous.mark_replaced();
        previous.finish(false);
    }

    fn agent(&self, owner_window: u64) -> Option<rdx_viewer_core::facade::AgentPill> {
        self.instance
            .borrow()
            .as_ref()
            .and_then(|instance| instance.agent_status(owner_window))
    }

    fn agent_control(&self, owner_window: u64, shown: rdx_viewer_core::facade::AgentPill) {
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.agent_control(owner_window, shown);
        }
    }

    fn mark_local_input(&self, owner_window: u64) {
        if let Some(instance) = self.instance.borrow().as_ref() {
            instance.notify_local_input(owner_window);
        }
    }
}

const WAYLAND_TOOL_DIRS: [&str; 4] = [
    "/usr/bin",
    "/usr/local/bin",
    "/bin",
    "/run/current-system/sw/bin",
];

fn linux_clipboard_available() -> bool {
    let wayland = std::env::var_os("WAYLAND_DISPLAY");
    let x11 = std::env::var_os("DISPLAY");
    clipboard_available_for(wayland.as_deref(), x11.as_deref(), || {
        has_wayland_clipboard_tools(&WAYLAND_TOOL_DIRS, effective_uid())
    })
}

fn clipboard_available_for(
    wayland_display: Option<&std::ffi::OsStr>,
    x11_display: Option<&std::ffi::OsStr>,
    has_wayland_tools: impl FnOnce() -> bool,
) -> bool {
    if wayland_display.is_some_and(|value| !value.is_empty()) {
        return has_wayland_tools();
    }
    x11_display.is_some_and(|value| !value.is_empty())
}

fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn has_wayland_clipboard_tools<P: AsRef<std::path::Path>>(dirs: &[P], allowed_uid: u32) -> bool {
    has_safe_tool(dirs, "wl-copy", allowed_uid) && has_safe_tool(dirs, "wl-paste", allowed_uid)
}

fn has_safe_tool<P: AsRef<std::path::Path>>(dirs: &[P], name: &str, allowed_uid: u32) -> bool {
    dirs.iter()
        .any(|dir| is_safe_executable(&dir.as_ref().join(name), allowed_uid))
}

fn is_safe_dir(path: &std::path::Path, allowed_uid: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_dir()
        && (meta.uid() == 0 || meta.uid() == allowed_uid)
        && (meta.permissions().mode() & 0o022 == 0)
}

fn is_safe_executable(path: &std::path::Path, allowed_uid: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Some(parent) = path.parent() else {
        return false;
    };
    if !is_safe_dir(parent, allowed_uid) {
        return false;
    }
    let Ok(link_meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if link_meta.uid() != 0 && link_meta.uid() != allowed_uid {
        return false;
    }
    let target = if link_meta.file_type().is_symlink() {
        let Ok(resolved) = std::fs::canonicalize(path) else {
            return false;
        };
        let Some(resolved_parent) = resolved.parent() else {
            return false;
        };
        if !is_safe_dir(resolved_parent, allowed_uid) {
            return false;
        }
        resolved
    } else {
        path.to_path_buf()
    };
    let Ok(meta) = std::fs::symlink_metadata(&target) else {
        return false;
    };
    let mode = meta.permissions().mode();
    meta.is_file()
        && (mode & 0o111 != 0)
        && (meta.uid() == 0 || meta.uid() == allowed_uid)
        && (mode & 0o022 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn clipboard_availability_gates_wayland_without_tools_and_headless_sessions() {
        let wl = Some(OsStr::new("wayland-0"));
        let x11 = Some(OsStr::new(":0"));
        let empty = Some(OsStr::new(""));
        assert!(clipboard_available_for(wl, x11, || true));
        assert!(!clipboard_available_for(wl, x11, || false));
        assert!(clipboard_available_for(wl, None, || true));
        assert!(!clipboard_available_for(wl, None, || false));
        assert!(clipboard_available_for(None, x11, || false));
        assert!(clipboard_available_for(empty, x11, || false));
        assert!(!clipboard_available_for(None, None, || true));
        assert!(!clipboard_available_for(empty, empty, || true));
    }

    #[test]
    fn wayland_tool_check_requires_both_safe_executables() {
        let dir = std::env::temp_dir().join(format!("rdx-app-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let uid = effective_uid();

        let copy = dir.join("wl-copy");
        let paste = dir.join("wl-paste");
        std::fs::write(&copy, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!has_wayland_clipboard_tools(&[&dir], uid));

        std::fs::write(&paste, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&paste, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(has_wayland_clipboard_tools(&[&dir], uid));
        assert!(!has_wayland_clipboard_tools(&[&dir], uid + 1));

        std::fs::set_permissions(&paste, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(!has_wayland_clipboard_tools(&[&dir], uid));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
