//! `rdx tui`: a full-screen terminal interface over the same data the CLI commands print.
//! It owns the terminal itself and does not reuse the join or host terminal code, which install
//! process-wide handlers and take over stdin.
mod access;
mod account;
mod app;
mod commands;
mod effects;
mod foreground;
mod guest;
mod host_access;
mod host_actions;
mod host_audio;
pub(crate) mod host_code;
mod host_mic;
mod host_p2p;
pub(crate) use rdx_ops::{host_status, host_words};
mod join;
mod lan_hosting;
mod launch_update;
mod listen;
mod listen_worker;
mod local_time;
mod media_route;
mod model;
mod names;
mod overlays;
mod pairing_choices;
mod pairing_watch;
pub(crate) mod palette;
mod progress;
mod quit;
mod remote_update;
mod sections;
mod session;
mod settings;
mod state;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod stream_pick;
mod tailnet;
mod tailnet_watch;
mod tailscale_qr;
mod target;
mod terminal;
mod tracking;
mod ui;
mod web_password;

use crate::launcher_owner::LauncherOwner;
use app::{init, update, Effect, Msg};
use effects::{panic_text, Workers};
use launch_update::LaunchUpdate;
use ratatui::{
    backend::CrosstermBackend,
    crossterm::event::{self, Event, MouseEvent, MouseEventKind},
    layout::Size,
    Terminal,
};
use state::{AccessShows, Foreground, Overlay, Session, State, Tab};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{self, IsTerminal, Stdout};
use std::mem::{discriminant, Discriminant};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use terminal::{termination_requested, TerminalGuard};
use ui::theme::Theme;

const TICK: Duration = Duration::from_millis(100);
const INPUT_POLL: Duration = Duration::from_millis(50);
const INPUT_STOP_WAIT: Duration = Duration::from_millis(500);

type Screen = Terminal<CrosstermBackend<Stdout>>;

/// Runs the interface until the user quits, the terminal goes away, or the launcher that
/// started `rdx` ends. `launcher` stays alive for the whole run.
pub fn run(launcher: Option<LauncherOwner>) -> Result<(), String> {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err("`rdx tui` needs an interactive terminal.".into());
    }
    // `NO_COLOR` makes crossterm drop every colour it is asked to write. The theme already
    // leaves colour out then, so what this lets through is the one thing drawn in fixed
    // colours: the pairing QR code, which does not scan in the terminal's own colours.
    ratatui::crossterm::style::force_color_output(true);
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    crate::windows_host_install::mute_progress();
    // A small file, read once before the terminal is taken, so that the first frame already
    // has the saved theme; everything later reads and saves it on a worker.
    let launch = settings::at_launch();
    let guard = TerminalGuard::enter()
        .map_err(|error| format!("Could not start the terminal interface: {error}"))?;
    let (messages, inbox) = mpsc::channel();
    let saved_update = launch.0.read.auto_update_at_launch();
    let launch_update = LaunchUpdate::spawn(&messages, saved_update);
    let outcome = Terminal::new(CrosstermBackend::new(io::stdout())).and_then(|mut screen| {
        event_loop(&mut screen, messages, &inbox, launcher.as_ref(), launch)
    });
    drop(guard);
    // After the terminal is the person's again: what this waits for is never drawn.
    launch_update.stop();
    let exit_error = outcome.map_err(|error| format!("The terminal interface stopped: {error}"))?;
    // A viewer whose cleanup could not be confirmed makes the run fail, as it does for the listener.
    if let Some(error) = exit_error {
        return Err(error);
    }
    if termination_requested() {
        return Err("The terminal interface was closed by a signal.".into());
    }
    Ok(())
}

fn event_loop(
    screen: &mut Screen,
    messages: Sender<Msg>,
    inbox: &Receiver<Msg>,
    launcher: Option<&LauncherOwner>,
    launch: (settings::Settings, Theme),
) -> io::Result<Option<String>> {
    let workers = Workers::spawn(&messages);
    let input = InputReader::spawn(messages);
    let outcome = drive(screen, inbox, &workers, launcher, launch);
    input.stop();
    outcome
}

#[derive(PartialEq, Eq)]
struct TickView {
    quit_armed: bool,
    notice: Option<(Instant, model::Tone, u64)>,
    overlay: Option<Discriminant<Overlay>>,
    session: Discriminant<Session>,
    foreground: Foreground,
    should_quit: bool,
    log_len: usize,
    devices_loading: bool,
    tracking_loading: bool,
    access_loading: bool,
    snippet_loading: bool,
    running: bool,
    has_progress: bool,
    is_shutting_down: bool,
}

impl TickView {
    fn capture(state: &State) -> Self {
        let notice = state.notice.as_ref().map(|notice| {
            let mut hasher = DefaultHasher::new();
            notice.text.hash(&mut hasher);
            (notice.expires, notice.tone, hasher.finish())
        });
        Self {
            quit_armed: state.is_quit_armed(),
            notice,
            overlay: state.overlay.as_ref().map(discriminant),
            session: discriminant(&state.session),
            foreground: state.foreground,
            should_quit: state.should_quit,
            log_len: state.log.len(),
            devices_loading: state.devices.load.is_in_flight,
            tracking_loading: state.tracking.load.is_in_flight,
            access_loading: state.access.load.is_in_flight,
            snippet_loading: state.access.snippet_load.is_in_flight,
            running: state.running.is_some(),
            has_progress: progress::shown(state).is_some(),
            is_shutting_down: state.is_shutting_down(),
        }
    }
}

fn has_live_animation(state: &State) -> bool {
    state.running.is_some()
        || progress::shown(state).is_some()
        || (state.tab == Tab::Devices
            && (state.devices.load.is_in_flight
                || !state.devices.load.is_loaded
                || !state.has_lan_report))
        || matches!(
            &state.overlay,
            Some(Overlay::Code | Overlay::HostCode { .. })
        )
        || (matches!(state.overlay, Some(Overlay::Track(_))) && state.tracking.load.is_in_flight)
        || matches!(
            state.overlay,
            Some(Overlay::Access(card))
                if match card.shows {
                    AccessShows::Devices => state.access.load.is_in_flight,
                    AccessShows::Snippet | AccessShows::Waiting => {
                        state.access.snippet_load.is_in_flight
                    }
                }
        )
}

fn is_mouse_moved(message: &Msg) -> bool {
    matches!(
        message,
        Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            ..
        })
    )
}

fn process_message(state: &mut State, message: Msg) -> (Vec<Effect>, bool) {
    if is_mouse_moved(&message) {
        if state.devices.wheel.is_none() {
            return (Vec::new(), false);
        }
        return (update(state, message), false);
    }
    if matches!(message, Msg::Tick(_)) {
        let before = TickView::capture(state);
        let effects = update(state, message);
        let dirty = has_live_animation(state) || before != TickView::capture(state);
        return (effects, dirty);
    }
    (update(state, message), true)
}

fn drive(
    screen: &mut Screen,
    inbox: &Receiver<Msg>,
    workers: &Workers,
    launcher: Option<&LauncherOwner>,
    (settings, theme): (settings::Settings, Theme),
) -> io::Result<Option<String>> {
    let (mut state, effects) = init(Instant::now(), screen.size()?);
    state.settings = settings;
    state.theme = theme;
    workers.run(effects);
    let mut next_tick = Instant::now() + TICK;
    let mut needs_draw = true;
    loop {
        if needs_draw {
            match draw(screen, &state) {
                // Only now has the person seen what the state holds.
                Ok(drawn) => host_code::after_draw(&mut state, drawn),
                Err(error) => draw_failed(&mut state, workers, error)?,
            }
            needs_draw = false;
        }
        let wait = next_tick.saturating_duration_since(Instant::now());
        let Some(first) = next_message(inbox, wait, &mut next_tick) else {
            return Ok(state.exit_error.take());
        };
        for message in std::iter::once(first).chain(inbox.try_iter()) {
            let (effects, dirty) = process_message(&mut state, message);
            workers.run(effects);
            needs_draw |= dirty;
        }
        let was_shutting_down = state.is_shutting_down();
        if should_stop(&mut state, launcher, workers)? {
            return Ok(state.exit_error.take());
        }
        if !was_shutting_down && state.is_shutting_down() {
            needs_draw = true;
        }
    }
}

/// A failed draw ends the run, unless the session worker still has a viewer open or may be
/// installing one for listening, or this interface hosts: then that is closed, cancelled or
/// stopped first.
fn draw_failed(state: &mut State, workers: &Workers, error: io::Error) -> io::Result<()> {
    if !state.has_work_to_finish() {
        return Err(match state.failure.take() {
            Some(reason) => failure_error(&reason, None),
            None => error,
        });
    }
    // The terminal is gone: close the viewer, or stop its start, or stop the host, before
    // leaving, and keep going without drawing until the worker has answered or the wait runs
    // out.
    if !state.is_shutting_down() && !terminal::is_active() {
        eprintln!("{}", leaving_line(state));
    }
    workers.run(update(state, Msg::Terminate));
    Ok(())
}

fn leaving_line(state: &State) -> &'static str {
    if state.session.is_active() {
        "Closing the session before exiting…"
    } else if state.foreground.is_owned() {
        "Stopping hosting before exiting…"
    } else if state.guest.has_work() {
        rdx_words::guest::TUI_LEAVING
    } else {
        "Stopping the viewer start before exiting…"
    }
}

/// Draws one frame and returns the size it was drawn at, which is the terminal's real size and
/// can differ from `state.size` until the resize event has been handled.
fn draw(screen: &mut Screen, state: &State) -> io::Result<Size> {
    let drawn = terminal::draw_if_active(|| screen.draw(|frame| ui::render(frame, state)));
    match drawn {
        Some(result) => result.map(|frame| frame.area.as_size()),
        None => Err(io::Error::other("a background task panicked")),
    }
}

fn failure_error(reason: &str, uncertain_cleanup: Option<&str>) -> io::Error {
    let extra = uncertain_cleanup
        .map(|text| format!(" {text}"))
        .unwrap_or_default();
    io::Error::other(format!("a background task failed: {reason}{extra}"))
}

/// Ok(true) when the user, a signal or the launcher ended the run and any open session has
/// closed; an error when a background task took the terminal down. A signal, a gone launcher,
/// a lost terminal or a failed task starts closing the session instead of ending the run at
/// once. After a task panic the panic hook has already restored the terminal, so the wait for
/// the viewer then runs without drawing.
fn should_stop(
    state: &mut State,
    launcher: Option<&LauncherOwner>,
    workers: &Workers,
) -> io::Result<bool> {
    let launcher_gone = launcher.is_some_and(|owner| !owner.alive());
    let is_terminal_active = terminal::is_active();
    if termination_requested() || launcher_gone || !is_terminal_active {
        workers.run(update(state, Msg::Terminate));
    }
    finish(state, is_terminal_active)
}

/// Whether the run ends now. Only once any session has closed (`should_quit`), and then a
/// background failure is the error, with an unconfirmed cleanup appended.
fn finish(state: &mut State, is_terminal_active: bool) -> io::Result<bool> {
    if !state.should_quit {
        return Ok(false);
    }
    if let Some(reason) = state.failure.take() {
        return Err(failure_error(&reason, state.exit_error.as_deref()));
    }
    if !is_terminal_active {
        return Err(io::Error::other("a background task failed"));
    }
    Ok(true)
}

/// The next queued message, or a tick when `wait` passes first. None when every sender is gone.
fn next_message(inbox: &Receiver<Msg>, wait: Duration, next_tick: &mut Instant) -> Option<Msg> {
    match inbox.recv_timeout(wait) {
        Ok(message) => Some(message),
        Err(RecvTimeoutError::Timeout) => {
            *next_tick = Instant::now() + TICK;
            Some(Msg::Tick(Instant::now()))
        }
        Err(RecvTimeoutError::Disconnected) => None,
    }
}

/// Forwards terminal events into the loop's message queue from its own thread.
struct InputReader {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl InputReader {
    fn spawn(messages: Sender<Msg>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let read_loop = || {
                while !flag.load(Ordering::SeqCst) {
                    if !forward_next_event(&messages) {
                        break;
                    }
                }
            };
            if let Err(payload) = catch_unwind(AssertUnwindSafe(read_loop)) {
                let reason = panic_text(payload.as_ref());
                let _ = messages.send(Msg::WorkerFailed(format!("input reader: {reason}")));
            }
        });
        Self { stop, thread }
    }

    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        // The thread wakes within one poll interval and reports a panic through the queue itself.
        // After a hangup crossterm's poll can spin past its timeout, so the wait is bounded and
        // the process ending takes the thread with it.
        let deadline = Instant::now() + INPUT_STOP_WAIT;
        while !self.thread.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if self.thread.is_finished() {
            let _ = self.thread.join();
        }
    }
}

/// The next terminal event, or None when none arrived within one poll interval.
fn read_event() -> io::Result<Option<Event>> {
    if event::poll(INPUT_POLL)? {
        event::read().map(Some)
    } else {
        Ok(None)
    }
}

/// Returns false when the input stream failed or the loop is gone.
fn forward_next_event(messages: &Sender<Msg>) -> bool {
    let Ok(event) = read_event() else {
        let _ = messages.send(Msg::InputLost);
        return false;
    };
    let message = match event {
        Some(Event::Key(key)) => Msg::Key {
            key,
            at: Instant::now(),
        },
        Some(Event::Mouse(mouse)) => Msg::Mouse(mouse),
        Some(Event::Resize(width, height)) => Msg::Resize(width, height),
        // Bracketed paste keeps pasted text from being read as keystrokes; only the palette
        // accepts it. Windows consoles deliver no paste events, so there it arrives as keys.
        Some(Event::Paste(text)) => Msg::Paste(text),
        Some(_) | None => return true,
    };
    messages.send(message).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State::new(Instant::now(), Size::new(80, 24))
    }

    #[test]
    fn the_run_goes_on_until_the_session_has_closed() {
        let mut state = state();
        state.failure = Some("synthetic".into());
        assert!(!finish(&mut state, true).unwrap());
        assert!(state.failure.is_some());
    }

    #[test]
    fn a_failure_ends_the_run_with_its_reason_and_any_unconfirmed_cleanup() {
        let mut state = state();
        state.should_quit = true;
        state.failure = Some("synthetic".into());
        state.exit_error = Some("Cleanup unconfirmed.".into());
        let error = finish(&mut state, true).unwrap_err();
        assert_eq!(
            error.to_string(),
            "a background task failed: synthetic Cleanup unconfirmed."
        );
    }

    #[test]
    fn a_restored_terminal_ends_the_run_as_a_failure_but_a_plain_quit_does_not() {
        let mut state = state();
        state.should_quit = true;
        assert!(finish(&mut state, false).is_err());
        assert!(finish(&mut state, true).unwrap());
    }

    #[test]
    fn idle_tick_skips_redraw_and_active_animation_or_expiry_redraws() {
        use crate::tui::model::Tone;
        use crate::tui::state::{Reload, RunningCommand};
        let mut state = state();
        state.devices.load.is_loaded = true;
        state.devices.load.is_in_flight = false;
        state.has_lan_report = true;
        let t0 = state.now;
        state.next_refresh = t0 + Duration::from_secs(60);
        state.next_host_poll = t0 + Duration::from_secs(60);
        state.next_lan_retry = t0 + Duration::from_secs(60);

        let (_, dirty) = process_message(&mut state, Msg::Tick(t0 + Duration::from_millis(100)));
        assert!(!dirty);

        state.running = Some(RunningCommand {
            label: "check".into(),
            reload: Reload::Nothing,
        });
        let (_, dirty) = process_message(&mut state, Msg::Tick(t0 + Duration::from_millis(200)));
        assert!(dirty);
        state.running = None;

        state.notify("hello", Tone::Good);
        let expires = state.notice.as_ref().unwrap().expires;
        let (_, dirty) = process_message(&mut state, Msg::Tick(t0 + Duration::from_millis(300)));
        assert!(!dirty);
        let (_, dirty) = process_message(&mut state, Msg::Tick(expires));
        assert!(dirty);
        assert!(state.notice.is_none());
    }

    #[test]
    fn mouse_moved_is_ignored_without_wheel_and_clears_wheel_without_redraw() {
        use ratatui::crossterm::event::KeyModifiers;
        let mut state = state();
        let moved = MouseEvent {
            kind: MouseEventKind::Moved,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };

        let (effects, dirty) = process_message(&mut state, Msg::Mouse(moved));
        assert!(effects.is_empty());
        assert!(!dirty);

        let scroll = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        let (_, dirty) = process_message(&mut state, Msg::Mouse(scroll));
        assert!(dirty);
        assert!(state.devices.wheel.is_some());

        let (_, dirty) = process_message(&mut state, Msg::Mouse(moved));
        assert!(!dirty);
        assert!(state.devices.wheel.is_none());
    }
}
