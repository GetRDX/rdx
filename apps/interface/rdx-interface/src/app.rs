//! The running app: what is set up inside GPUI's application before the home window opens,
//! and the home window itself, opened through [`window::open`].

use crate::appearance;
use crate::commands;
use crate::connect::join;
use crate::directory;
use crate::faults::Faults;
use crate::fonts;
use crate::home::{self, FindComputer, FocusNext, FocusPrev, Home, HomeParts, RefreshComputers};
use crate::hub::HubRunner;
use crate::slot::Slot;
use crate::text_size::{TextAction, TextLarger, TextNormal, TextSmaller};
use crate::window;
use crate::{pairing, sheet};
use gpui::{
    App, AppContext, Bounds, KeyBinding, QuitMode, TitlebarOptions, WindowBounds, WindowHandle,
    WindowOptions, px, size,
};
use rdx_control::interface::UpdateFailure;
use rdx_words::interface;
use std::sync::Arc;

gpui::actions!(rdx_interface, [Quit, ShowSettings]);

const WINDOW_WIDTH: f32 = 980.;
const WINDOW_HEIGHT: f32 = 680.;
const MIN_WINDOW_WIDTH: f32 = 560.;
const MIN_WINDOW_HEIGHT: f32 = 420.;

/// Starts the app in `cx` with the slot this process holds, and where `rdx update` opened it
/// again after the update it asked for did not go through, that failure.
pub fn start(cx: &mut App, slot: Slot, faults: Faults, update_failed: Option<UpdateFailure>) {
    // The interface instance decides when the app ends, on every platform: GPUI's own
    // last-window rule (the default off macOS) would race it.
    cx.set_quit_mode(QuitMode::Explicit);
    gpui_base::init(cx);
    let bundled_mono_loaded = fonts::load(cx);
    appearance::init(cx, faults, bundled_mono_loaded);
    bind_keys(cx);
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &TextLarger, cx| appearance::text_action(TextAction::Larger, cx));
    cx.on_action(|_: &TextSmaller, cx| appearance::text_action(TextAction::Smaller, cx));
    cx.on_action(|_: &TextNormal, cx| appearance::text_action(TextAction::Normal, cx));
    #[cfg(target_os = "macos")]
    set_menus(cx);
    match open_home(cx, faults, update_failed) {
        Ok(home) => {
            slot.serve(
                home.into(),
                move |cx| match open_home(cx, faults, None) {
                    Ok(home) => {
                        record_opened_in_background(cx);
                        Some(home.into())
                    }
                    Err(error) => {
                        eprintln!("The home window did not reopen: {error:#}");
                        None
                    }
                },
                cx,
            );
            cx.activate(true);
            record_opened_in_background(cx);
        }
        Err(error) => {
            // The slot goes with this process: a later launch takes it.
            eprintln!("The home window did not open: {error:#}");
            cx.quit();
        }
    }
}

fn open_home(
    cx: &mut App,
    faults: Faults,
    update_failed: Option<UpdateFailure>,
) -> gpui::Result<WindowHandle<Home>> {
    let platform = rdx_app::platform(Arc::new(directory::StderrLog))
        .inspect_err(|error| eprintln!("The platform services could not be started: {error}"))
        .ok();
    let (updates, updated) = async_channel::unbounded();
    let parts = HomeParts {
        faults,
        platform: platform.clone(),
        connector: join::connector(faults, platform, updates, cx),
        updates: updated,
        hub: cx.new(|cx| HubRunner::new(faults, cx)),
        update_failed,
    };
    let bounds = Bounds::centered(None, size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(interface::WINDOW_TITLE.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    window::open(cx, options, |window, cx| {
        cx.new(|cx| Home::new(parts, window, cx))
    })
}

/// Tells the RDX app that started this launch that its window is open, through the launch
/// record (`rdx_app::interface_launch`): the home window opened, or the launch handed over to
/// the interface that runs, which raised its own. A record that cannot be saved is logged by
/// its kind alone and changes nothing here; the app's watch then ends unconfirmed or, where
/// this launch ends, takes it as failed.
pub fn record_opened() {
    if let Err(error) = rdx_app::interface_launch::record_opened(&crate::version::line()) {
        log::warn!("The launch record was not saved ({:?})", error.kind());
    }
}

fn record_opened_in_background(cx: &App) {
    cx.background_executor()
        .spawn(async { record_opened() })
        .detach();
}

/// The text size's keys: Cmd on macOS, Ctrl elsewhere, with =, +, - and 0.
#[cfg(target_os = "macos")]
const TEXT_KEYS: [&str; 4] = ["cmd-=", "cmd-+", "cmd--", "cmd-0"];
#[cfg(not(target_os = "macos"))]
const TEXT_KEYS: [&str; 4] = ["ctrl-=", "ctrl-+", "ctrl--", "ctrl-0"];

/// Find and refresh keys: Cmd on macOS, Ctrl elsewhere.
#[cfg(target_os = "macos")]
const FIND_KEY: &str = "cmd-f";
#[cfg(not(target_os = "macos"))]
const FIND_KEY: &str = "ctrl-f";

#[cfg(target_os = "macos")]
const REFRESH_KEY: &str = "cmd-r";
#[cfg(not(target_os = "macos"))]
const REFRESH_KEY: &str = "ctrl-r";

#[cfg(target_os = "macos")]
const SETTINGS_KEY: &str = "cmd-,";
#[cfg(not(target_os = "macos"))]
const SETTINGS_KEY: &str = "ctrl-,";

fn bind_keys(cx: &mut App) {
    let [bigger, bigger_shifted, smaller, normal] = TEXT_KEYS;
    let context = Some(home::KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("tab", FocusNext, context),
        KeyBinding::new("shift-tab", FocusPrev, context),
        // The text input binds this key to its own Search, which a single line does not handle,
        // so the key falls through to Find.
        KeyBinding::new(FIND_KEY, FindComputer, context),
        KeyBinding::new(REFRESH_KEY, RefreshComputers, context),
        KeyBinding::new(SETTINGS_KEY, ShowSettings, None),
        KeyBinding::new(bigger, TextLarger, None),
        KeyBinding::new(bigger_shifted, TextLarger, None),
        KeyBinding::new(smaller, TextSmaller, None),
        KeyBinding::new(normal, TextNormal, None),
    ]);
    bind_go_keys(cx);
    // Deeper contexts than the home window's: while focus is in a sheet, its Tab, Shift-Tab and
    // Escape win, and in the pairing code field its Backspace, Enter and Paste.
    sheet::bind_keys(cx);
    pairing::paint::bind_keys(cx);
    #[cfg(target_os = "macos")]
    cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
    // Settings was a window of its own on macOS; elsewhere it is a page, and Escape leaves it.
    #[cfg(not(target_os = "macos"))]
    {
        use crate::home::LeaveSettings;
        cx.bind_keys([KeyBinding::new("escape", LeaveSettings, context)]);
    }
}

/// Go shortcuts: Cmd+1..4 on macOS, Ctrl+1..4 on Windows and Linux.
fn bind_go_keys(cx: &mut App) {
    use gpui::KeyBindingContextPredicate;
    use std::rc::Rc;
    let context = Rc::new(
        KeyBindingContextPredicate::parse(home::KEY_CONTEXT).expect("the home key context parses"),
    );
    let bindings: Vec<KeyBinding> = commands::GO_PAGES
        .into_iter()
        .enumerate()
        .filter_map(|(place, page)| {
            let action = commands::go_action(page)?;
            KeyBinding::load(
                &commands::go_key(place),
                action,
                Some(Rc::clone(&context)),
                false,
                None,
                cx,
            )
            .ok()
        })
        .collect();
    cx.bind_keys(bindings);
}

/// The Go menu: one item per page of `commands::GO_PAGES`, titled as the page's tab is.
#[cfg(target_os = "macos")]
fn go_menu_items() -> Vec<gpui::MenuItem> {
    commands::GO_PAGES
        .into_iter()
        .filter_map(|page| {
            Some(gpui::MenuItem::Action {
                name: crate::pages::tab_title(page).into(),
                action: commands::go_action(page)?,
                os_action: None,
                checked: false,
                disabled: false,
            })
        })
        .collect()
}

/// The app menu with Check for Updates, Settings, Paste Guest Link and Quit, in the Mac app's
/// order, the Edit menu with the text input's
/// own editing commands and Find, the View menu with the text size, the Go menu with the pages,
/// and the Help menu with Show Welcome. A command is enabled only while the focused window can do
/// it (`commands`).
#[cfg(target_os = "macos")]
fn set_menus(cx: &mut App) {
    use crate::home::{CheckForUpdates, PasteGuestLink, ShowWelcome};
    use gpui::{Menu, MenuItem, OsAction};
    use gpui_base::input as text;
    use rdx_words::{app, app_shell};
    let app_name = interface::WINDOW_TITLE;
    cx.set_menus([
        Menu::new(app_name).items([
            MenuItem::action(app_shell::CHECK_FOR_UPDATES, CheckForUpdates),
            MenuItem::separator(),
            MenuItem::action(app::MENU_SETTINGS, ShowSettings),
            MenuItem::action(rdx_words::guest::PASTE_GUEST_LINK, PasteGuestLink),
            MenuItem::separator(),
            MenuItem::action(app::quit_app(app_name), Quit),
        ]),
        Menu::new(app::MENU_EDIT).items([
            MenuItem::os_action(app::MENU_CUT, text::Cut, OsAction::Cut),
            MenuItem::os_action(app::MENU_COPY, text::Copy, OsAction::Copy),
            MenuItem::os_action(app::MENU_PASTE, text::Paste, OsAction::Paste),
            MenuItem::os_action(app::MENU_SELECT_ALL, text::SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action(app_shell::MENU_FIND, FindComputer),
        ]),
        Menu::new(interface::VIEW_MENU).items([
            MenuItem::action(interface::TEXT_BIGGER, TextLarger),
            MenuItem::action(interface::TEXT_NORMAL, TextNormal),
            MenuItem::action(interface::TEXT_SMALLER, TextSmaller),
        ]),
        Menu::new(app_shell::GO_MENU).items(go_menu_items()),
        Menu::new(interface::HELP_MENU)
            .items([MenuItem::action(app_shell::SHOW_WELCOME, ShowWelcome)]),
    ]);
}
