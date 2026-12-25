//! The look every window draws in, decided in one place: the person's preferences, the latest
//! platform signals (`rdx-interface-signals`) and GPUI's own light or dark go into
//! `rdx_app::look::resolve`, and a window takes every colour, its rem size, motion and (on
//! Windows) its backdrop from the `Resolved` that gives. Nothing here decides a colour.
//!
//! The preferences are read off the main thread at launch; until they are in, the defaults
//! hold. The signals are read where their crate allows: on macOS on the main thread, elsewhere
//! on a thread of their own, since a read there can take up to a second. Each change (a
//! signals watch, GPUI's appearance, a choice on the Settings page, the preferences arriving)
//! updates the [`Appearance`] global, which every window observes and applies. A choice is used
//! at once and saved by the interface's one writer ([`crate::prefs_writer`]).

use crate::faults::Faults;
use crate::fonts::{self, Faces};
use crate::prefs_writer::{self, Failures, PrefSave, PrefsWriter, SaveReport};
use crate::text_size::{self, TextAction};
use gpui::{App, BorrowAppContext, Global, Hsla, Rems, Window, WindowAppearance, px, rems};
use gpui_base::{Theme as BaseTheme, input::CursorBlink};
use rdx_app::look::resolve::{self, BASE_REM_PX, Choices, Resolved, Signals, SystemColours};
use rdx_app::prefs::{self, AppPrefs, Mono, TextSize, Theme};
use rdx_interface_signals::Reading;
use std::io;
use std::time::Duration;

const CARET_BLINK_INTERVAL: Duration = Duration::from_millis(500);
const CARET_BLINK_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// What the look is decided from, as the app knows it now.
pub struct Appearance {
    prefs: AppPrefs,
    /// The saved preferences have been read; until then `prefs` holds the defaults.
    has_read_prefs: bool,
    writer: PrefsWriter,
    /// The choices that could not be saved and have not been since.
    failures: Failures,
    signals: Signals,
    mono: &'static str,
    /// The family the sans roles are set in, chosen once from the installed families.
    sans: &'static str,
    /// The font families the text system has, populated lazily when a system face lookup is needed.
    families: Option<Vec<String>>,
    bundled_mono_loaded: bool,
    /// Cached resolved looks for `toolkit_dark = false` (`[0]`) and `toolkit_dark = true` (`[1]`).
    resolved_cache: [Resolved; 2],
    /// The source of the signals, kept for as long as the app runs.
    source: Option<SignalSource>,
}

impl Global for Appearance {}

impl Appearance {
    /// What `window` draws in now.
    pub fn resolved(&self, window: &Window) -> Resolved {
        self.resolve(is_toolkit_dark(window.appearance()))
    }

    fn resolve(&self, toolkit_dark: bool) -> Resolved {
        self.resolved_cache[usize::from(toolkit_dark)].clone()
    }

    fn rebuild_resolved(&mut self) {
        self.resolved_cache = build_resolved(&self.signals, &self.prefs);
    }

    fn pick_mono(&mut self, choice: Mono, cx: &App) -> &'static str {
        if choice == Mono::Bundled && self.bundled_mono_loaded {
            return fonts::BUNDLED_MONO;
        }
        let families = self
            .families
            .get_or_insert_with(|| cx.text_system().all_font_names());
        fonts::mono_family(choice, families)
    }

    /// Whether the Welcome was finished once, as the saved preferences say; None until they
    /// are read.
    pub fn welcome_shown(&self) -> Option<bool> {
        self.has_read_prefs.then_some(self.prefs.welcome_shown)
    }

    /// The families the type roles are set in.
    pub fn faces(&self) -> Faces {
        Faces {
            sans: self.sans,
            mono: self.mono,
        }
    }

    /// The preferences as the app uses them now (the defaults until [`Self::has_read_prefs`]).
    pub fn prefs(&self) -> &AppPrefs {
        &self.prefs
    }

    /// Whether the saved preferences have been read. A choice made before would save over a
    /// value that was never read.
    pub fn has_read_prefs(&self) -> bool {
        self.has_read_prefs
    }

    /// Whether a choice is in use that could not be saved.
    pub fn has_failed_save(&self) -> bool {
        self.failures.has_failed()
    }

    /// The interface's one preferences writer.
    pub fn writer(&self) -> &PrefsWriter {
        &self.writer
    }
}

/// A choice the Settings page makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Theme(Theme),
    Mono(Mono),
    TextSize(TextSize),
    /// Whether the updater checks by itself.
    CheckForUpdates(bool),
}

/// Sets the defaults up and starts reading the preferences and the signals. Call it inside
/// the running application, after [`fonts::load`]: the macOS signals read the application's
/// own appearance.
pub fn init(cx: &mut App, faults: Faults, bundled_mono_loaded: bool) {
    let prefs = AppPrefs::default();
    let families = (fonts::needs_sans_scan() || !bundled_mono_loaded || prefs.mono == Mono::System)
        .then(|| cx.text_system().all_font_names());
    let (sans, mono) = match families.as_deref() {
        Some(installed) => (
            fonts::sans_family(installed),
            fonts::mono_family(prefs.mono, installed),
        ),
        None => (fonts::sans_family(&[]), fonts::BUNDLED_MONO),
    };
    let (reports, reported) = async_channel::unbounded();
    let writer = if faults.is_prefs_save_failed() {
        // The development fault: no save reaches the store, and each is reported failed.
        PrefsWriter::start(|_| Err(io::Error::other("a development fault")), reports)
    } else {
        PrefsWriter::start(prefs_writer::store, reports)
    };
    cx.spawn(async move |cx| {
        while let Ok(report) = reported.recv().await {
            cx.update(|cx| saved(report, cx));
        }
    })
    .detach();
    let signals = Signals::default();
    let resolved_cache = build_resolved(&signals, &prefs);
    cx.set_global(Appearance {
        prefs,
        has_read_prefs: false,
        writer,
        failures: Failures::default(),
        signals,
        mono,
        sans,
        families,
        bundled_mono_loaded,
        resolved_cache,
        source: None,
    });
    sync_cursor_blink(true, cx);
    let loading = cx.background_executor().spawn(async { prefs::load() });
    cx.spawn(async move |cx| {
        let prefs = loading.await;
        cx.update(|cx| {
            cx.update_global::<Appearance, _>(|appearance, cx| {
                appearance.prefs = prefs;
                appearance.has_read_prefs = true;
                appearance.mono = appearance.pick_mono(prefs.mono, cx);
                appearance.rebuild_resolved();
            });
            set_chrome(prefs.theme, cx);
        })
    })
    .detach();
    let source = SignalSource::start(cx);
    cx.global_mut::<Appearance>().source = Some(source);
}

fn build_resolved(signals: &Signals, prefs: &AppPrefs) -> [Resolved; 2] {
    [false, true].map(|toolkit_dark| {
        resolve::resolve(
            signals,
            &Choices {
                theme: prefs.theme,
                app_text_size: prefs.text_size,
                toolkit_dark,
            },
        )
    })
}

fn sync_cursor_blink(animates: bool, cx: &mut App) {
    let policy = if animates {
        CursorBlink::blinking(CARET_BLINK_INTERVAL).with_idle_timeout(CARET_BLINK_IDLE_TIMEOUT)
    } else {
        CursorBlink::steady()
    };
    if BaseTheme::global(cx).cursor_blink != policy {
        BaseTheme::global_mut(cx).cursor_blink = policy;
    }
}

/// Applies the look to `window`: its rem size and backdrop, and the app's motion. A window
/// calls it as it opens and whenever [`Appearance`] changes.
pub fn apply(window: &mut Window, cx: &mut App) {
    let resolved = cx.global::<Appearance>().resolved(window);
    window.set_rem_size(px(resolved.rem_size()));
    #[cfg(target_os = "windows")]
    window.set_background_appearance(match resolved.base_layer() {
        resolve::BaseLayer::Translucent => gpui::WindowBackgroundAppearance::MicaBackdrop,
        resolve::BaseLayer::Solid => gpui::WindowBackgroundAppearance::Opaque,
    });
    let animates = resolved.animates();
    cx.set_reduce_motion(!animates);
    sync_cursor_blink(animates, cx);
}

/// The windows' own frame and title bar take the theme: light or dark where one is chosen, the
/// system's where it follows the system (on macOS; GPUI does nothing elsewhere). The toolkit's
/// light or dark that the resolver reads then follows the same choice, and the resolver itself
/// reads it only for the system theme.
fn set_chrome(theme: Theme, cx: &mut App) {
    cx.set_window_appearance(match theme {
        Theme::System => None,
        Theme::Light => Some(WindowAppearance::Light),
        Theme::Dark => Some(WindowAppearance::Dark),
    });
}

/// GPUI says the window's light or dark changed. The macOS signals read the appearance
/// themselves, and the portal on Linux says dark apart from GPUI, so they are read again.
pub fn appearance_changed(cx: &mut App) {
    if let Some(source) = &cx.global::<Appearance>().source {
        source.read_again();
    }
    cx.update_global::<Appearance, _>(|_, _| {});
}

/// A save ended. One that failed is said on standard error in a line that names no value, and
/// the choice stays in use until the app quits; the Settings page says so and offers Retry.
fn saved(report: SaveReport, cx: &mut App) {
    if let Err(kind) = report.result {
        eprintln!("A preference was not saved ({:?}): {kind}", report.key);
    }
    cx.update_global::<Appearance, _>(|appearance, _| appearance.failures.record(report));
}

/// Saves again the current value of each choice that could not be saved.
pub fn retry_failed_saves(cx: &App) {
    let appearance = cx.global::<Appearance>();
    for save in appearance.failures.retries(&appearance.prefs) {
        appearance.writer.save(save);
    }
}

/// A choice on the Settings page: used at once in every window and saved off the main thread.
/// Nothing happens before the saved preferences are read, or for the text size where the OS
/// owns it, or for the value already in use.
pub fn choose(choice: Choice, cx: &mut App) {
    match choice {
        Choice::Theme(theme) => set_theme(theme, cx),
        Choice::Mono(mono) => set_mono(mono, cx),
        Choice::TextSize(size) => text_action(TextAction::To(size), cx),
        Choice::CheckForUpdates(is_on) => set_check_for_updates(is_on, cx),
    }
}

fn set_check_for_updates(is_on: bool, cx: &mut App) {
    let appearance = cx.global::<Appearance>();
    if !appearance.has_read_prefs || appearance.prefs.check_for_updates == is_on {
        return;
    }
    cx.update_global::<Appearance, _>(|appearance, _| {
        appearance.prefs.check_for_updates = is_on;
        appearance.writer.save(PrefSave::CheckForUpdates(is_on));
    });
}

fn set_theme(theme: Theme, cx: &mut App) {
    let appearance = cx.global::<Appearance>();
    if !appearance.has_read_prefs || appearance.prefs.theme == theme {
        return;
    }
    cx.update_global::<Appearance, _>(|appearance, _| {
        appearance.prefs.theme = theme;
        appearance.rebuild_resolved();
        appearance.writer.save(PrefSave::Theme(theme));
    });
    set_chrome(theme, cx);
}

fn set_mono(mono: Mono, cx: &mut App) {
    let appearance = cx.global::<Appearance>();
    if !appearance.has_read_prefs || appearance.prefs.mono == mono {
        return;
    }
    cx.update_global::<Appearance, _>(|appearance, cx| {
        appearance.prefs.mono = mono;
        appearance.mono = appearance.pick_mono(mono, cx);
        appearance.writer.save(PrefSave::Mono(mono));
    });
}

/// A text-size action: the next size is used at once and saved off the main thread. A size
/// that could not be saved is said on the Settings page and still used until the app quits.
pub fn text_action(action: TextAction, cx: &mut App) {
    let appearance = cx.global::<Appearance>();
    // Whether the OS owns the size does not depend on light or dark.
    let is_from_os = appearance.resolve(false).is_text_size_from_os();
    let current = appearance
        .has_read_prefs
        .then_some(appearance.prefs.text_size);
    let Some(size) = text_size::after(action, current, is_from_os) else {
        return;
    };
    cx.update_global::<Appearance, _>(|appearance, _| {
        appearance.prefs.text_size = size;
        appearance.rebuild_resolved();
        appearance.writer.save(PrefSave::TextSize(size));
    });
}

/// A colour of the look (`0xRRGGBB`) as GPUI draws it.
pub fn colour(value: u32) -> Hsla {
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place a look value becomes a GPUI colour; the rest of the interface asks here"
    )]
    let rgba = gpui::rgb(value);
    rgba.into()
}

/// A length that grows with the window's rem, which is how the text size reaches every
/// height that holds text. Spacing, rules and the status mark stay in pixels.
pub fn rem(points: u16) -> Rems {
    rems(f32::from(points) / BASE_REM_PX)
}

fn is_toolkit_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

/// The one hop from what the signals crate read to what the resolver is given: a field-by-field
/// copy, in which an absent signal stays absent.
fn signals(reading: &Reading) -> Signals {
    Signals {
        dark: reading.dark,
        increased_contrast: reading.increased_contrast,
        forced_colours: reading.forced_colours,
        system_colours: reading.system_colours.map(|colours| SystemColours {
            window: colours.window,
            window_text: colours.window_text,
            hot_light: colours.hot_light,
            gray_text: colours.gray_text,
            highlight: colours.highlight,
            highlight_text: colours.highlight_text,
        }),
        accent: reading.accent,
        reduce_motion: reading.reduce_motion,
        reduce_transparency: reading.reduce_transparency,
        text_scale: reading.text_scale,
    }
}

fn take_reading(reading: &Reading, cx: &mut App) {
    let signals = signals(reading);
    if cx.global::<Appearance>().signals == signals {
        return;
    }
    cx.update_global::<Appearance, _>(|appearance, _| {
        appearance.signals = signals;
        appearance.rebuild_resolved();
    });
}

/// Starts the watch, which asks for a read at each change, and says what it could not follow.
fn watch_signals(waker: async_channel::Sender<()>) -> Option<rdx_interface_signals::Watch> {
    match rdx_interface_signals::watch(move || {
        let _ = waker.try_send(());
    }) {
        Ok(watch) => {
            for error in watch.not_followed() {
                eprintln!("A display setting is not followed while the app runs: {error}");
            }
            Some(watch)
        }
        Err(error) => {
            eprintln!("The display settings are not followed while the app runs: {error}");
            None
        }
    }
}

/// Where the signals are read, and how a read is asked for again.
struct SignalSource {
    /// Asks for a read. Full means one is already asked for; the wakes coalesce.
    wake: async_channel::Sender<()>,
    /// The macOS watch, held on the main thread for the app's life.
    #[cfg(target_os = "macos")]
    _watch: Option<rdx_interface_signals::Watch>,
}

impl SignalSource {
    fn read_again(&self) {
        let _ = self.wake.try_send(());
    }

    /// macOS: the signals are read on the main thread, which the appearance and the accent
    /// need, and each wake reads them again there.
    #[cfg(target_os = "macos")]
    fn start(cx: &mut App) -> Self {
        let (wake, woken) = async_channel::bounded::<()>(1);
        take_reading(&rdx_interface_signals::read(), cx);
        let watch = watch_signals(wake.clone());
        cx.spawn(async move |cx| {
            while woken.recv().await.is_ok() {
                cx.update(|cx| take_reading(&rdx_interface_signals::read(), cx));
            }
        })
        .detach();
        Self {
            wake,
            _watch: watch,
        }
    }

    /// Windows and Linux: a read can take up to a second, and the watch's start waits for its
    /// first answer, so both run on a thread of their own, which holds the watch for the app's
    /// life and hands each reading to the main thread.
    #[cfg(not(target_os = "macos"))]
    fn start(cx: &mut App) -> Self {
        let (wake, woken) = async_channel::bounded::<()>(1);
        let (tell, told) = async_channel::bounded::<Reading>(1);
        let waker = wake.clone();
        let reader = std::thread::Builder::new()
            .name("rdx-interface-signals".into())
            .spawn(move || read_on_this_thread(waker, woken, tell));
        if let Err(error) = reader {
            eprintln!("The display settings are not read: {error}");
        }
        cx.spawn(async move |cx| {
            while let Ok(reading) = told.recv().await {
                cx.update(|cx| take_reading(&reading, cx));
            }
        })
        .detach();
        Self { wake }
    }
}

/// Reads once, starts the watch, then reads again at each wake, until the main thread has
/// gone. The watch lives on this thread, which it must not leave.
#[cfg(not(target_os = "macos"))]
fn read_on_this_thread(
    waker: async_channel::Sender<()>,
    woken: async_channel::Receiver<()>,
    tell: async_channel::Sender<Reading>,
) {
    if tell.send_blocking(rdx_interface_signals::read()).is_err() {
        return;
    }
    let _watch = watch_signals(waker);
    while woken.recv_blocking().is_ok() {
        if tell.send_blocking(rdx_interface_signals::read()).is_err() {
            return;
        }
    }
}
