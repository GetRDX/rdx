//! The session chrome on a real hidden window: what it builds, where it answers the pointer,
//! what a click and a key come to. No session, no picture and no composition: drawing the
//! parts on surfaces needs a desktop that is shown, and is checked on one
//! (`examples/chrome_window_check.rs`). The model is what a session that is connecting would
//! give.

use std::rc::Rc;
use std::sync::Once;

use rdx_app_windows::kit::win::system_appearance;
use rdx_app_windows::kit::{ControlType, ElementData, SystemAppearance, Theme, Variant};
use rdx_viewer_core::facade::{
    AgentPill, CardAction, EndedReason, InputState, PathInfo, PathWord, QualityAvailability,
    QualitySettings, SessionState, SessionStats,
};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassExW, SetWindowPos,
    SWP_NOMOVE, SWP_NOZORDER, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_SETFOCUS, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};

use super::session::{CardInputs, Command, SessionChrome};
use crate::chrome::model::{status, Popover, QualityField, RowAction, SessionModel, VideoHealth};

unsafe extern "system" fn procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    // SAFETY: the default handling of this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            lpszClassName: w!("RdxChromeTest"),
            ..Default::default()
        };
        // SAFETY: registers a class of this module with a window procedure of this module.
        assert_ne!(unsafe { RegisterClassExW(&class) }, 0);
    });
}

struct Fixture {
    window: HWND,
    chrome: Rc<SessionChrome>,
    client: (i32, i32),
}

fn model() -> SessionModel {
    SessionModel {
        has_clipboard_service: true,
        // The host answered with the clipboard feature.
        features: vec!["clipboard".to_owned()],
        ..SessionModel::default()
    }
}

fn inputs() -> CardInputs {
    CardInputs {
        name: "Studio".to_owned(),
        state_since_ms: 0,
        reported: None,
        was_inside_tailscale: false,
        can_retry: true,
        video: VideoHealth::Fine,
        forgetting: None,
    }
}

impl Fixture {
    fn new() -> Fixture {
        // SAFETY: initialises COM for this test thread, as the host asks.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        register_class();
        // SAFETY: creates a hidden top-level window of the class above on this thread.
        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("RdxChromeTest"),
                w!("chrome test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                1000,
                700,
                None,
                None,
                None,
                None,
            )
        }
        .expect("a window can be created");
        let chrome = SessionChrome::new(window, "Studio", inputs(), model())
            .expect("the chrome can be made");
        // The desktop's text size and contrast are the account's to choose and vary from one
        // computer to the next: the parts lay out at 100% text, no high contrast.
        chrome.host.update(|kit| {
            kit.set_theme(Theme::resolve(
                &SystemAppearance::light(system_appearance().grid),
                Variant::AlwaysDark,
            ));
        });
        let mut rect = windows::Win32::Foundation::RECT::default();
        // SAFETY: reads this window's client rectangle.
        unsafe { GetClientRect(window, &mut rect) }.unwrap();
        let client = (rect.right - rect.left, rect.bottom - rect.top);
        chrome
            .resized(client, None, 0)
            .expect("the parts can be built");
        // The window has the keyboard, as a window that is in use does.
        chrome.message(WM_SETFOCUS, WPARAM(0), LPARAM(0));
        Fixture {
            window,
            chrome: Rc::new(chrome),
            client,
        }
    }

    fn elements(&self) -> Vec<ElementData> {
        self.chrome
            .host
            .view(|kit| kit.snapshot().elements().to_vec())
    }

    fn named(&self, name: &str) -> ElementData {
        self.elements()
            .into_iter()
            .find(|element| element.name == name)
            .unwrap_or_else(|| panic!("no element named {name}"))
    }

    fn names(&self) -> Vec<String> {
        self.elements().into_iter().map(|e| e.name).collect()
    }

    fn centre(&self, name: &str) -> (i32, i32) {
        let bounds = self.named(name).bounds;
        (
            (bounds.left + bounds.right) / 2,
            (bounds.top + bounds.bottom) / 2,
        )
    }

    fn click(&self, at: (i32, i32)) -> Vec<Command> {
        let point = LPARAM((at.0 as isize & 0xffff) | ((at.1 as isize) << 16));
        let mut commands = self.chrome.pointer(WM_MOUSEMOVE, WPARAM(0), point, 0);
        commands.extend(self.chrome.pointer(WM_LBUTTONDOWN, WPARAM(1), point, 0));
        commands.extend(self.chrome.pointer(WM_LBUTTONUP, WPARAM(0), point, 0));
        commands
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: destroys the window this fixture created.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

fn path_button() -> String {
    "Connection path".to_owned()
}

#[test]
fn a_connecting_session_has_its_pill_and_a_card_with_cancel() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    let names = f.names();
    for expected in [
        "Session controls",
        "Connection path",
        "Quality",
        "Keyboard",
        "Clipboard",
        "Fullscreen, off",
        "Disconnect",
        "Session status",
        "Connecting to Studio…",
        "Cancel",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "{expected} in {names:?}"
        );
    }
    assert!(
        names.iter().any(|n| n == "Remote desktop of Studio"),
        "the picture is one element"
    );
    // The buttons know their place among their kind, which a screen reader says.
    let disconnect = f.named("Disconnect");
    assert_eq!(disconnect.position, Some((6, 6)));
    assert_eq!(disconnect.control_type, ControlType::Button);
}

#[test]
fn the_pointer_belongs_to_the_chrome_where_it_stands_and_to_the_video_elsewhere() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    let on_pill = f.centre("Quality");
    assert!(f.chrome.hit(on_pill));
    assert!(f.chrome.hit(f.centre("Cancel")));
    assert!(!f.chrome.hit((5, 5)));
    assert!(!f.chrome.hit((f.client.0 - 5, f.client.1 - 5)));
}

/// The agent's control is one press, whatever the agent does: the window decides between
/// Stop and Resume by where the agent stands.
#[test]
fn clicking_the_agents_control_asks_for_it_whether_the_agent_acts_or_waits() {
    let f = Fixture::new();
    for (state, name) in [
        (AgentPill::Controlling, "Agent controlling, Stop"),
        (AgentPill::Paused, "Paused, Resume"),
    ] {
        f.chrome.with_model(|model| model.agent = Some(state));
        f.chrome.refresh(0).unwrap();
        assert_eq!(f.click(f.centre(name)), [Command::AgentControl]);
    }
}

#[test]
fn clicking_the_pills_buttons_asks_for_what_they_name() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    assert_eq!(f.click(f.centre("Disconnect")), [Command::Disconnect]);
    assert_eq!(
        f.click(f.centre("Fullscreen, off")),
        [Command::ToggleFullscreen]
    );
    assert_eq!(
        f.click(f.centre("Cancel")),
        [Command::Card(CardAction::Cancel)]
    );
}

#[test]
fn a_popover_opens_under_its_button_with_the_rows_the_model_gives_and_closes_again() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    assert_eq!(
        f.click(f.centre("Quality")),
        [Command::PopoverChanged(true)],
        "the machine is told it is open"
    );
    assert!(f.chrome.is_popover_open());
    f.chrome.refresh(10).unwrap();
    let names = f.names();
    for expected in ["Options", "Auto", "Manual", "Show Statistics"] {
        assert!(
            names.iter().any(|n| n.contains(expected)),
            "{expected} in {names:?}"
        );
    }
    let options = f.named("Options");
    let button = f.named("Quality");
    assert!(
        options.bounds.top >= button.bounds.bottom,
        "under the button"
    );
    assert!(f.chrome.hit(f.centre("Show Statistics")));
    // The same button closes it.
    assert_eq!(
        f.click(f.centre("Quality")),
        [Command::PopoverChanged(false)]
    );
    f.chrome.refresh(20).unwrap();
    assert!(!f.names().iter().any(|n| n == "Options"));
}

#[test]
fn choosing_a_row_of_a_popover_asks_for_it() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    f.click(f.centre(&path_button()));
    f.chrome.refresh(10).unwrap();
    let at = f.centre("Keep media inside Tailscale");
    assert_eq!(
        f.click(at),
        [Command::Row(RowAction::SetMediaInsideTailscale(true))]
    );
}

#[test]
fn the_path_word_shows_when_the_core_has_one_and_widens_the_pill() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    let before = f.named(&path_button()).bounds;
    f.chrome.with_model(|model| {
        model.path = Some(PathInfo {
            word: PathWord::Relayed,
            sentence: "Relayed through Tailscale".to_owned(),
        });
    });
    f.chrome.refresh(10).unwrap();
    let after = f.named("Connection path, Relayed").bounds;
    assert!(after.right - after.left > before.right - before.left);
}

#[test]
fn the_chord_takes_the_keyboard_into_the_pill_tab_walks_it_and_the_chord_brings_it_back() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    assert!(!f.chrome.has_keyboard());
    let outcome = f.chrome.chord(100);
    assert!(outcome.enters_pill && outcome.toggles_pin);
    assert!(f.chrome.has_keyboard());
    let focus = |f: &Fixture| {
        f.chrome
            .host
            .view(|kit| kit.snapshot().focus())
            .and_then(|key| f.elements().into_iter().find(|e| e.key == key))
            .map(|e| e.name)
    };
    assert_eq!(focus(&f).as_deref(), Some("Connection path"));
    let (handled, _) = f.chrome.key(WM_KEYDOWN, WPARAM(0x09), LPARAM(0));
    assert!(handled);
    assert_eq!(focus(&f).as_deref(), Some("Quality"));
    let outcome = f.chrome.chord(200);
    assert!(!outcome.enters_pill && outcome.toggles_pin);
    assert!(!f.chrome.has_keyboard());
    assert_eq!(focus(&f), None);
}

#[test]
fn choosing_a_row_with_the_keyboard_changes_it_in_place_and_the_keyboard_stays_on_it() {
    let f = Fixture::new();
    // A session that shows its desktop has no card between the pill and the popover.
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    f.chrome.chord(100);
    // Return on the path button opens its popover, and Tab walks to the box in it.
    // A key goes down and comes up, as Space acts when it comes up.
    let press = |vk: u16| {
        let (handled, mut commands) = f.chrome.key(WM_KEYDOWN, WPARAM(usize::from(vk)), LPARAM(0));
        let (_, more) = f.chrome.key(WM_KEYUP, WPARAM(usize::from(vk)), LPARAM(0));
        commands.extend(more);
        (handled, commands)
    };
    let (_, opened) = press(0x0D);
    assert_eq!(opened, [Command::PopoverChanged(true)]);
    f.chrome.refresh(110).unwrap();
    for _ in 0..6 {
        press(0x09);
    }
    let focused = |f: &Fixture| {
        let focus = f.chrome.host.view(|kit| kit.snapshot().focus());
        f.elements().into_iter().find(|e| Some(e.key) == focus)
    };
    let before = focused(&f).expect("the box has the keyboard");
    assert_eq!(before.name, "Keep media inside Tailscale");
    let (_, chosen) = press(0x20);
    assert_eq!(
        chosen,
        [Command::Row(RowAction::SetMediaInsideTailscale(true))]
    );

    // The window applies it to the model and refreshes: the box says on, and it is the same
    // box with the keyboard still on it.
    f.chrome
        .with_model(|model| model.is_media_inside_tailscale = true);
    f.chrome.refresh(120).unwrap();
    let after = focused(&f).expect("the keyboard is still on it");
    assert_eq!(after.key, before.key, "the box was not made again");
    assert_eq!(
        after.patterns.toggle,
        Some(rdx_app_windows::kit::ToggleState::On)
    );
    // And a second choice undoes it.
    let (_, chosen) = press(0x20);
    assert_eq!(
        chosen,
        [Command::Row(RowAction::SetMediaInsideTailscale(false))]
    );
}

#[test]
fn a_popover_that_has_to_be_built_again_keeps_the_keyboard_on_the_row_it_was_on() {
    let f = Fixture::new();
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    f.chrome.chord(100);
    let press = |vk: u16| {
        let (handled, mut commands) = f.chrome.key(WM_KEYDOWN, WPARAM(usize::from(vk)), LPARAM(0));
        let (_, more) = f.chrome.key(WM_KEYUP, WPARAM(usize::from(vk)), LPARAM(0));
        commands.extend(more);
        (handled, commands)
    };
    // The keyboard's popover has a note that changes with the host's answer.
    press(0x09);
    press(0x09);
    press(0x0D);
    f.chrome.refresh(110).unwrap();
    for _ in 0..8 {
        press(0x09);
    }
    let focused = |f: &Fixture| {
        let focus = f.chrome.host.view(|kit| kit.snapshot().focus());
        f.elements()
            .into_iter()
            .find(|e| Some(e.key) == focus)
            .map(|e| e.name)
    };
    let name = focused(&f).expect("a row has the keyboard");
    f.chrome
        .with_model(|model| model.features = vec!["clipboard".to_owned(), "cursor".to_owned()]);
    f.chrome.refresh(120).unwrap();
    assert_eq!(focused(&f).as_deref(), Some(name.as_str()));
}

#[test]
fn escape_closes_a_popover_first_and_then_gives_the_keyboard_back() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    f.chrome.chord(100);
    f.click(f.centre("Quality"));
    f.chrome.refresh(110).unwrap();
    let (_, commands) = f.chrome.key(WM_KEYDOWN, WPARAM(0x1B), LPARAM(0));
    assert_eq!(commands, [Command::PopoverChanged(false)]);
    assert!(!f.chrome.is_popover_open());
    let (_, commands) = f.chrome.key(WM_KEYDOWN, WPARAM(0x1B), LPARAM(0));
    assert_eq!(commands, [Command::LeavePill]);
}

#[test]
fn a_session_that_ended_offers_try_again_and_close_and_takes_the_keyboard_for_the_card() {
    let f = Fixture::new();
    f.chrome.state_changed(
        SessionState::Ended {
            reason: EndedReason::HostStopped,
        },
        1000,
    );
    f.chrome.refresh(1000).unwrap();
    let names = f.names();
    assert!(names.iter().any(|n| n == "The host stopped."), "{names:?}");
    assert!(names.iter().any(|n| n == "Try Again"));
    assert!(names.iter().any(|n| n == "Close"));
    assert!(
        f.chrome.has_keyboard(),
        "nothing is sent, so the card has it"
    );
    let (handled, commands) = f.chrome.key(WM_KEYDOWN, WPARAM(0x0D), LPARAM(0));
    assert!(handled);
    assert_eq!(commands, [Command::Card(CardAction::TryAgain)]);
}

#[test]
fn the_statistics_show_only_when_asked_for_and_there_are_numbers() {
    let f = Fixture::new();
    f.chrome
        .with_model(|model| model.is_showing_statistics = true);
    f.chrome.refresh(0).unwrap();
    assert!(
        !f.names().iter().any(|n| n == "Statistics"),
        "no numbers yet"
    );
    f.chrome.with_model(|model| {
        model.stats = Some(SessionStats {
            encoded_width: Some(1920),
            encoded_height: Some(1080),
            ..SessionStats::default()
        });
        model.input = Some(InputState::Controlling);
    });
    f.chrome.refresh(10).unwrap();
    let names = f.names();
    assert!(names.iter().any(|n| n == "Statistics"), "{names:?}");
    assert!(names.iter().any(|n| n == "1920 × 1080"));
    assert!(names.iter().any(|n| n == "Copy Diagnostics"));
    f.chrome
        .with_model(|model| model.is_showing_statistics = false);
    f.chrome.refresh(20).unwrap();
    assert!(!f.names().iter().any(|n| n == "Statistics"));
}

#[test]
fn a_toast_waits_for_its_time_then_shows_and_leaves_after_eight_seconds() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    f.chrome.show_toast(
        "The connection is poor.".to_owned(),
        vec!["Switch to Auto".to_owned()],
    );
    assert!(!f.names().iter().any(|n| n == "The connection is poor."));
    f.chrome.tick(100, false).unwrap();
    let names = f.names();
    assert!(
        names.iter().any(|n| n == "The connection is poor."),
        "{names:?}"
    );
    assert!(names.iter().any(|n| n == "Switch to Auto"));
    assert!(names.iter().any(|n| n == "Close"));
    f.chrome.tick(8200, false).unwrap();
    assert!(!f.names().iter().any(|n| n == "The connection is poor."));
}

fn available(f: &Fixture, requested: QualitySettings) {
    f.chrome.with_model(|model| {
        model.quality = Some(status(QualityAvailability::Available, requested));
    });
}

#[test]
fn the_quality_popover_opens_with_the_modes_and_a_slider_for_each_limit() {
    let f = Fixture::new();
    available(&f, QualitySettings::default());
    f.chrome.refresh(0).unwrap();
    assert_eq!(f.chrome.open_popover_kind(), None);
    f.click(f.centre("Quality"));
    f.chrome.refresh(10).unwrap();
    assert_eq!(f.chrome.open_popover_kind(), Some(Popover::Quality));
    let names = f.names();
    for expected in [
        "Auto",
        "Manual",
        "Resolution, 100 %",
        "Priority, Balanced",
        "Frame rate, No limit",
        "Bitrate, No limit",
        "Sharp text",
        "Smooth motion",
        "Low bandwidth",
        "Show Statistics",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "{expected} in {names:?}"
        );
    }
    let slider = f.named("Priority, Balanced");
    assert_eq!(slider.control_type, ControlType::Slider);
    assert!(slider.enabled);
    // The whole popover stands in the view.
    let options = f.named("Options").bounds;
    assert!(options.bottom <= f.client.1, "{options:?}");
    f.click(f.centre("Quality"));
    assert_eq!(f.chrome.open_popover_kind(), None);
}

#[test]
fn moving_a_slider_asks_for_the_value_it_stands_at() {
    let f = Fixture::new();
    available(&f, QualitySettings::default());
    f.chrome.refresh(0).unwrap();
    f.click(f.centre("Quality"));
    f.chrome.refresh(10).unwrap();
    let bounds = f.named("Priority, Balanced").bounds;
    let right_end = (bounds.right - 2, (bounds.top + bounds.bottom) / 2);
    let commands = f.click(right_end);
    assert!(
        commands.contains(&Command::Slide(QualityField::Priority, 4)),
        "{commands:?}"
    );
    // A mode is a plain row: its settings are the model's, not the control's.
    let commands = f.click(f.centre("Manual"));
    assert!(
        matches!(
            commands.as_slice(),
            [Command::Row(RowAction::SetQuality(_))]
        ),
        "{commands:?}"
    );
}

/// The least window has no room for all the rows: they page, and every one can be reached
/// with the buttons that appear, in a popover that keeps to the view.
#[test]
fn a_popover_taller_than_the_view_pages_and_every_row_can_be_reached() {
    let f = Fixture::new();
    available(&f, QualitySettings::default());
    f.chrome.resized((480, 320), None, 0).unwrap();
    f.chrome.refresh(0).unwrap();
    f.click(f.centre("Quality"));
    f.chrome.refresh(10).unwrap();
    // The wheel scrolls the menu and stays inside the window. A notch is 120, and a
    // smaller turn waits until one has accumulated. Off the menu, the picture keeps it.
    let on_menu = f.centre("Options");
    assert!(f.chrome.scroll_wheel(-120, (1, 1)).is_none());
    assert_eq!(f.chrome.scroll_wheel(120, on_menu), Some(false));
    assert_eq!(f.chrome.scroll_wheel(-60, on_menu), Some(false));
    assert_eq!(f.chrome.scroll_wheel(-60, on_menu), Some(true));
    f.chrome.refresh(11).unwrap();
    let scrolled = f.named("Options").bounds;
    assert!(scrolled.bottom <= 320, "scrolled: {scrolled:?}");
    assert!(
        !f.names().iter().any(|name| name == "Auto"),
        "the first row left the menu: {:?}",
        f.names()
    );
    assert_eq!(f.chrome.scroll_wheel(120, f.centre("Options")), Some(true));
    f.chrome.refresh(12).unwrap();
    assert!(f.names().iter().any(|name| name == "Auto"));
    let wanted = [
        "Auto",
        "Manual",
        "Resolution, 100 %",
        "Priority, Balanced",
        "Frame rate, No limit",
        "Bitrate, No limit",
        "Sharp text",
        "Smooth motion",
        "Low bandwidth",
        "Show Statistics",
        // The next sessions' frame-rate cap and codec, the rows that once sat under the
        // window's edge.
        "Display maximum",
        "30 fps",
        "60 fps",
        "120 fps",
        "144 fps",
        "240 fps",
        "Automatic",
        "H.264",
    ];
    // The rows of `wanted` on this page, each inside the menu, which keeps to the window.
    let page_rows = |page: &str| {
        let options = f.named("Options").bounds;
        assert!(options.bottom <= 320, "page {page}: {options:?}");
        let names = f
            .names()
            .into_iter()
            .filter(|name| wanted.contains(&name.as_str()));
        names
            .inspect(|name| {
                let bounds = f.named(name).bounds;
                assert!(
                    bounds.top >= options.top && bounds.bottom <= options.bottom,
                    "page {page}: {name} {bounds:?} in {options:?}"
                );
            })
            .collect::<Vec<_>>()
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut pages = 0;
    loop {
        seen.extend(page_rows(&pages.to_string()));
        let more = f.named("More options");
        if !more.enabled {
            break;
        }
        pages += 1;
        assert!(pages < wanted.len(), "paging does not end");
        assert_eq!(
            f.click(f.centre("More options")),
            [Command::PopoverChanged(true)]
        );
        f.chrome.refresh(10 + pages as u64).unwrap();
    }
    assert!(pages >= 1, "the rows do not all fit the least window");
    assert_eq!(seen.len(), wanted.len(), "reached {seen:?}");
    // The first page is the way back. Pages shrink toward the end of the menu, where the
    // last rows stand alone at the top, so the way back takes at least as many presses.
    assert!(f.named("Previous options").enabled);
    let mut presses = 0;
    while f.named("Previous options").enabled {
        presses += 1;
        assert!(presses <= wanted.len(), "paging back does not end");
        assert_eq!(
            f.click(f.centre("Previous options")),
            [Command::PopoverChanged(true)]
        );
        f.chrome.refresh(100 + presses as u64).unwrap();
        page_rows(&format!("back {presses}"));
    }
    assert!(presses >= pages, "{presses} presses back, {pages} on");
    assert!(!f.named("Previous options").enabled);
    assert!(f.names().iter().any(|n| n == "Auto"));
    // A window with the room for the frame-rate and codec rows too has no paging at all.
    f.chrome
        .resized((f.client.0, 2 * f.client.1), None, 200)
        .unwrap();
    f.chrome.refresh(210).unwrap();
    assert!(!f.names().iter().any(|n| n == "More options"));
}

/// While the pointer holds a slider the model's report of it is not the person's last word:
/// the slider stays where the pointer put it, and says so, and follows the model after.
#[test]
fn a_slider_the_pointer_holds_keeps_its_value_and_follows_the_model_after_the_release() {
    let f = Fixture::new();
    available(&f, QualitySettings::default());
    f.chrome.refresh(0).unwrap();
    f.click(f.centre("Quality"));
    f.chrome.refresh(10).unwrap();
    let value = |f: &Fixture, name: &str| f.named(name).patterns.range_value.unwrap().value;
    let bounds = f.named("Priority, Balanced").bounds;
    let end = lparam((bounds.right - 2, (bounds.top + bounds.bottom) / 2));
    f.chrome.pointer(WM_MOUSEMOVE, WPARAM(0), end, 20);
    f.chrome.pointer(WM_LBUTTONDOWN, WPARAM(1), end, 20);
    assert!(f.chrome.is_capturing());
    // An older report arrives while the slider is held.
    f.chrome.with_model(|model| {
        model.wanted = Some(QualitySettings {
            priority: 1,
            ..QualitySettings::default()
        });
    });
    f.chrome.refresh(30).unwrap();
    assert_eq!(value(&f, "Priority, Leaning performance"), 4.0, "held");
    f.chrome.pointer(WM_LBUTTONUP, WPARAM(0), end, 40);
    f.chrome.with_model(|model| {
        model.wanted = Some(QualitySettings {
            priority: 0,
            ..QualitySettings::default()
        });
    });
    f.chrome.refresh(50).unwrap();
    assert_eq!(value(&f, "Priority, Performance"), 0.0, "let go");
}

#[test]
fn toward_a_host_without_quality_the_sliders_are_disabled_and_ask_for_nothing() {
    let f = Fixture::new();
    f.chrome.with_model(|model| {
        model.quality = Some(status(
            QualityAvailability::HostUnsupported,
            QualitySettings::default(),
        ));
    });
    f.chrome.refresh(0).unwrap();
    f.click(f.centre("Quality"));
    f.chrome.refresh(10).unwrap();
    let names = f.names();
    assert!(
        names
            .iter()
            .any(|n| n == "This host's version does not support quality controls"),
        "{names:?}"
    );
    let slider = f.named("Priority, Balanced");
    assert!(!slider.enabled);
    assert!(!f.named("Manual").enabled);
    let bounds = slider.bounds;
    let commands = f.click((bounds.right - 2, (bounds.top + bounds.bottom) / 2));
    assert!(commands.is_empty(), "{commands:?}");
    assert!(f.named("Show Statistics").enabled);
}

/// The sliders and boxes follow the model in place, so a keyboard that is on one stays on
/// it, and what a slider says is what the model says.
#[test]
fn a_change_of_the_model_moves_the_sliders_in_place_and_changes_what_they_say() {
    let f = Fixture::new();
    available(&f, QualitySettings::default());
    f.chrome.refresh(0).unwrap();
    f.click(f.centre("Quality"));
    f.chrome.refresh(10).unwrap();
    let before = f.named("Priority, Balanced").key;
    f.chrome.with_model(|model| {
        model.wanted = Some(QualitySettings {
            priority: 4,
            max_fps: 60,
            ..QualitySettings::default()
        });
    });
    f.chrome.refresh(20).unwrap();
    let names = f.names();
    assert!(!names.iter().any(|n| n == "Priority, Balanced"));
    assert_eq!(f.named("Priority, Quality").key, before, "the same control");
    assert!(names.iter().any(|n| n == "Frame rate, 60 fps"));
}

#[test]
fn the_statistics_panel_shows_only_the_numbers_the_core_has() {
    let f = Fixture::new();
    f.chrome
        .with_model(|model| model.is_showing_statistics = true);
    f.chrome.with_model(|model| {
        model.stats = Some(SessionStats {
            encoded_width: Some(1920),
            encoded_height: Some(1080),
            ..SessionStats::default()
        });
    });
    f.chrome.refresh(0).unwrap();
    let names = f.names();
    assert!(!names.iter().any(|n| n == "Host target"), "{names:?}");
    assert!(!names.iter().any(|n| n == "–"), "no dash rows");
    // A number that arrives gives its row, in a panel built again.
    f.chrome.with_model(|model| {
        if let Some(stats) = model.stats.as_mut() {
            stats.host_fps_cap = Some(60);
        }
    });
    f.chrome.refresh(1100).unwrap();
    let names = f.names();
    assert!(names.iter().any(|n| n == "Frame-rate cap"), "{names:?}");
    assert!(names.iter().any(|n| n == "60 fps"));
}

/// All the rows there are would not stand in the least window; the panel keeps to the view
/// and keeps its button.
#[test]
fn the_statistics_panel_keeps_to_a_small_window_and_keeps_its_button() {
    let f = Fixture::new();
    f.chrome
        .with_model(|model| model.is_showing_statistics = true);
    f.chrome.with_model(|model| {
        model.stats = Some(SessionStats {
            encoded_width: Some(1920),
            encoded_height: Some(1080),
            frames_presented_per_second: Some(60.0),
            bitrate_received_bps: Some(8_000_000),
            rtt_us: Some(12_000),
            receive_to_present_us: Some(9_000),
            datagram_size: Some(1200),
            loss_fraction: Some(0.01),
            frames_decoded_not_presented: Some(3),
            host_target_bitrate_bps: Some(8_000_000),
            host_fps_cap: Some(60),
            host_capture_width: Some(1280),
            host_capture_height: Some(720),
            host_max_qp: Some(36),
            picture_delay_us: Some(40_000),
            ..SessionStats::default()
        });
    });
    f.chrome.resized((480, 320), None, 0).unwrap();
    f.chrome.refresh(0).unwrap();
    let panel = f.named("Statistics").bounds;
    assert!(panel.bottom <= 320, "{panel:?} in a view 320 high");
    let copy = f.named("Copy Diagnostics").bounds;
    assert!(copy.bottom <= panel.bottom && copy.top >= panel.top);
    assert!(f.chrome.hit(f.centre("Copy Diagnostics")));
}

const LONG_NOTICE: &str =
    "The connection is too slow for this picture. A lower resolution would keep it smooth.";

fn toast_actions() -> Vec<String> {
    vec![
        "Switch to Auto".to_owned(),
        "Don't show again for this host".to_owned(),
    ]
}

#[test]
fn a_toast_with_a_long_sentence_and_two_actions_wraps_to_stay_inside_a_narrow_window() {
    let f = Fixture::new();
    f.chrome.resized((500, 400), None, 0).unwrap();
    f.chrome.refresh(0).unwrap();
    f.chrome.show_toast(LONG_NOTICE.to_owned(), toast_actions());
    f.chrome.tick(100, false).unwrap();
    for name in [
        LONG_NOTICE,
        "Switch to Auto",
        "Don't show again for this host",
        "Close",
    ] {
        let bounds = f.named(name).bounds;
        assert!(
            bounds.left >= 0 && bounds.right <= 500 && bounds.bottom <= 400,
            "{name} {bounds:?}"
        );
    }
    let toast = f.named("Connection").bounds;
    let message = f.named(LONG_NOTICE).bounds;
    assert!(
        message.bottom - message.top > 20,
        "the sentence wraps onto lines"
    );
    assert!(
        f.named("Switch to Auto").bounds.top >= message.bottom,
        "under the sentence"
    );
    assert!(toast.right <= 500);
    assert_eq!(
        f.click(f.centre("Don't show again for this host")),
        [Command::ToastAction(1)]
    );
    assert_eq!(
        f.click(f.centre("Switch to Auto")),
        [Command::ToastAction(0)]
    );
    assert_eq!(f.click(f.centre("Close")), [Command::DismissToast]);
}

#[test]
fn a_toast_that_fits_a_wide_window_stands_on_one_line() {
    let f = Fixture::new();
    f.chrome.resized((1800, 900), None, 0).unwrap();
    f.chrome.refresh(0).unwrap();
    f.chrome.show_toast(LONG_NOTICE.to_owned(), toast_actions());
    f.chrome.tick(100, false).unwrap();
    let message = f.named(LONG_NOTICE).bounds;
    let toast = f.named("Connection").bounds;
    let button = f.named("Close").bounds;
    assert!(
        toast.bottom - toast.top < 2 * (button.bottom - button.top),
        "one line: the toast is not two buttons high"
    );
    let action = f.named("Switch to Auto").bounds;
    assert!(
        action.left >= message.right,
        "the actions follow the sentence"
    );
}

/// The core is told when the pill shows and hides, so that no notice appears under it.
#[test]
fn the_pills_machine_reports_each_change_of_its_shown_state_once() {
    let f = Fixture::new();
    assert!(
        f.chrome.toolbar_is_shown(),
        "pinned while no session presents"
    );
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    let mut reports = Vec::new();
    for now in (0..=5_000).step_by(100) {
        f.chrome.tick(now, false).unwrap();
        reports.extend(f.chrome.take_toolbar_report());
    }
    assert_eq!(reports.last(), Some(&false), "the peek ended: {reports:?}");
    assert!(!f.chrome.toolbar_is_shown());
    assert_eq!(f.chrome.take_toolbar_report(), None, "told once");
    f.chrome.pointer_moved(Some((500, 2)), false, 6_000);
    f.chrome.tick(6_100, false).unwrap();
    assert_eq!(f.chrome.take_toolbar_report(), Some(true));
    assert!(f.chrome.toolbar_is_shown());
}

/// One application's window shows none of the session's controls over the app: no anchor,
/// and no pill where the pointer would call it up, until the chord pins the pill, which then
/// shows and is told to the session; the chord again hides it.
#[test]
fn one_apps_window_has_no_anchor_and_shows_the_pill_only_while_the_chord_pins_it() {
    let f = Fixture::new();
    f.chrome.set_app_stream(true, 0);
    assert!(!f.chrome.toolbar_is_shown(), "not even while it connects");
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    assert!(!f.names().iter().any(|name| name == "Show toolbar"));
    f.chrome.pointer_moved(Some((500, 2)), false, 100);
    f.chrome.tick(200, false).unwrap();
    assert!(
        !f.chrome.toolbar_is_shown(),
        "the pointer at the top calls up nothing"
    );
    assert!(!f.chrome.hit(f.centre("Session controls")));
    let _ = f.chrome.take_toolbar_report();
    f.chrome.chord(300);
    f.chrome.refresh(300).unwrap();
    assert!(f.chrome.toolbar_is_shown());
    assert_eq!(f.chrome.take_toolbar_report(), Some(true));
    assert!(f.chrome.hit(f.centre("Session controls")));
    f.chrome.chord(400);
    f.chrome.refresh(400).unwrap();
    assert!(!f.chrome.toolbar_is_shown());
    assert_eq!(f.chrome.take_toolbar_report(), Some(false));
}

/// In one application's window the pill is not left pinned behind the person: Escape or a
/// click back into the application takes it down, which the session is told, and the tab opens
/// it again. It hangs centred under the tab wherever the desktop's anchor was left, and its way
/// out says that it ends the stream.
#[test]
fn one_apps_window_takes_its_pinned_pill_down_and_hangs_it_centred_under_the_tab() {
    let f = Fixture::new();
    f.chrome.set_anchor(0.25);
    f.chrome.set_app_stream(true, 0);
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.chord(100);
    f.chrome.refresh(100).unwrap();
    assert!(f.chrome.toolbar_is_shown());
    let _ = f.chrome.take_toolbar_report();
    let (middle, _) = f.centre("Session controls");
    assert!(
        (middle - f.client.0 / 2).abs() <= 1,
        "{middle} of {}",
        f.client.0
    );
    assert!(f.names().iter().any(|name| name == "End stream"));
    assert!(f.chrome.unpin(200));
    f.chrome.refresh(200).unwrap();
    assert!(!f.chrome.toolbar_is_shown());
    assert_eq!(f.chrome.take_toolbar_report(), Some(false));
    assert!(!f.chrome.has_keyboard());
    assert!(!f.chrome.unpin(300), "nothing is left to take down");
    f.chrome.chord(400);
    f.chrome.refresh(400).unwrap();
    assert!(f.chrome.toolbar_is_shown(), "the tab opens it again");
}

#[test]
fn the_parts_stand_in_pixels_at_the_windows_scale() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    f.chrome.scale_changed(192, f.client, 0).unwrap();
    let button = f.named("Quality").bounds;
    assert!(button.bottom - button.top >= 50, "28 DIPs at 200 percent");
}

#[test]
fn rebuilding_for_a_new_size_keeps_the_pill_centred() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    // SAFETY: resizes this test's own window.
    unsafe {
        SetWindowPos(f.window, None, 0, 0, 1400, 900, SWP_NOMOVE | SWP_NOZORDER).unwrap();
    }
    let mut rect = windows::Win32::Foundation::RECT::default();
    // SAFETY: reads this window's client rectangle.
    unsafe { GetClientRect(f.window, &mut rect) }.unwrap();
    f.chrome
        .resized((rect.right, rect.bottom), None, 0)
        .unwrap();
    let pill = f.named("Session controls").bounds;
    let middle = (pill.left + pill.right) / 2;
    assert!(
        (middle - rect.right / 2).abs() <= 2,
        "{middle} of {}",
        rect.right
    );
}

// What is drawn, read back from the pixels of a texture the parts are drawn on exactly as
// they are drawn on a surface of the composition.

use rdx_app_windows::kit::{ControlId, PxRect};
use windows::core::Interface;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;

use super::surface::{draw, Renderer};
use crate::window::win::composition::direct3d_device;

/// A drawn part: premultiplied BGRA rows, as the surface holds them.
struct Picture {
    width: usize,
    height: usize,
    bytes: Vec<u8>,
}

impl Picture {
    /// The pixel at a place of the picture as (red, green, blue, alpha).
    fn at(&self, x: usize, y: usize) -> (u8, u8, u8, u8) {
        let i = (y * self.width + x) * 4;
        (
            self.bytes[i + 2],
            self.bytes[i + 1],
            self.bytes[i],
            self.bytes[i + 3],
        )
    }

    fn any(&self, area: PxRect, is: impl Fn((u8, u8, u8, u8)) -> bool) -> bool {
        (area.top.max(0) as usize..(area.bottom.max(0) as usize).min(self.height)).any(|y| {
            (area.left.max(0) as usize..(area.right.max(0) as usize).min(self.width))
                .any(|x| is(self.at(x, y)))
        })
    }
}

const MARGIN: i32 = 10;

/// Draws `control` of the fixture's kit on a texture that covers `rect` and `MARGIN`
/// pixels around it, and reads it back.
fn drawn(f: &Fixture, control: ControlId, rect: PxRect) -> Picture {
    let device = direct3d_device().expect("a Direct3D device");
    let (width, height) = (
        (rect.right - rect.left + 2 * MARGIN) as u32,
        (rect.bottom - rect.top + 2 * MARGIN) as u32,
    );
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut target = None;
    // SAFETY: makes a texture of a format and size the device takes.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut target)) }.expect("a texture");
    let target: ID3D11Texture2D = target.expect("a texture");
    let dxgi: IDXGISurface = target.cast().expect("a surface");
    let renderer = Renderer::new().expect("a renderer");
    draw(
        &renderer,
        &f.chrome.host,
        control,
        &dxgi,
        POINT { x: 0, y: 0 },
        (rect.left - MARGIN, rect.top - MARGIN),
    )
    .expect("the part can be drawn");

    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    let mut staging = None;
    // SAFETY: makes a texture that the CPU can read, and copies the drawn one into it.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .expect("a staging texture");
        let staging: ID3D11Texture2D = staging.expect("a staging texture");
        let context = device.GetImmediateContext().expect("a context");
        context.CopyResource(&staging, &target);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("the pixels can be read");
        let mut bytes = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height as usize {
            let line = std::slice::from_raw_parts(
                mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize),
                width as usize * 4,
            );
            bytes.extend_from_slice(line);
        }
        context.Unmap(&staging, 0);
        Picture {
            width: width as usize,
            height: height as usize,
            bytes,
        }
    }
}

fn group_and_rect(f: &Fixture, name: &str) -> (ControlId, PxRect) {
    let element = f.named(name);
    (element.key.control, element.bounds)
}

#[test]
fn the_pill_is_a_dark_rounded_shape_with_white_icons_over_nothing() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    let (group, rect) = group_and_rect(&f, "Session controls");
    let picture = drawn(&f, group, rect);
    let margin = MARGIN as usize;
    let middle = (
        margin + (rect.right - rect.left) as usize / 2,
        margin + (rect.bottom - rect.top) as usize / 2,
    );
    let (r, g, b, a) = picture.at(middle.0, middle.1);
    assert!(a >= 0xD0, "the surface is almost opaque: alpha {a:#x}");
    assert!(
        r < 0x50 && g < 0x50 && b < 0x50,
        "and dark: {r:#x} {g:#x} {b:#x}"
    );
    assert_eq!(
        picture.at(0, 0).3,
        0,
        "nothing in the far corner of the surface"
    );
    assert_eq!(picture.at(picture.width - 1, picture.height - 1).3, 0);
    // The corner of the pill's rectangle is outside its fully rounded shape: only the
    // shadow's faint rings stand there.
    assert!(
        picture.at(margin, margin).3 < 0x40,
        "{:?}",
        picture.at(margin, margin)
    );
    // A white mark stands in the button that closes the session.
    let disconnect = f.named("Disconnect").bounds;
    let area = PxRect {
        left: disconnect.left - rect.left + MARGIN,
        top: disconnect.top - rect.top + MARGIN,
        right: disconnect.right - rect.left + MARGIN,
        bottom: disconnect.bottom - rect.top + MARGIN,
    };
    assert!(
        picture.any(area, |(r, g, b, a)| a == 255
            && r > 0xC0
            && g > 0xC0
            && b > 0xC0),
        "an icon in white"
    );
}

#[test]
fn a_relayed_path_has_an_amber_dot_and_a_local_one_has_none() {
    let f = Fixture::new();
    let amber = |(r, g, b, a): (u8, u8, u8, u8)| {
        a == 255 && r > 0xE0 && (0x80..0xB0).contains(&g) && b < 0x40
    };
    let in_path = |f: &Fixture, group: ControlId, rect: PxRect| {
        let picture = drawn(f, group, rect);
        let path = f.named("Connection path, Relayed").bounds;
        let area = PxRect {
            left: path.left - rect.left + MARGIN,
            top: path.top - rect.top + MARGIN,
            right: path.right - rect.left + MARGIN,
            bottom: path.bottom - rect.top + MARGIN,
        };
        (picture, area)
    };
    f.chrome.with_model(|model| {
        model.path = Some(PathInfo {
            word: PathWord::Relayed,
            sentence: String::new(),
        });
    });
    f.chrome.refresh(0).unwrap();
    let (group, rect) = group_and_rect(&f, "Session controls");
    let (picture, area) = in_path(&f, group, rect);
    assert!(picture.any(area, amber), "the dot is amber when relayed");

    f.chrome.with_model(|model| {
        model.path = Some(PathInfo {
            word: PathWord::Local,
            sentence: String::new(),
        });
    });
    f.chrome.refresh(10).unwrap();
    let (group, rect) = group_and_rect(&f, "Session controls");
    let local = f.named("Connection path, Local").bounds;
    let picture = drawn(&f, group, rect);
    let area = PxRect {
        left: local.left - rect.left + MARGIN,
        top: local.top - rect.top + MARGIN,
        right: local.right - rect.left + MARGIN,
        bottom: local.bottom - rect.top + MARGIN,
    };
    assert!(!picture.any(area, amber));
}

#[test]
fn the_card_is_drawn_over_the_picture_with_its_words_in_the_surface_and_a_shadow_around_it() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    let (group, rect) = group_and_rect(&f, "Session status");
    let picture = drawn(&f, group, rect);
    let margin = MARGIN as usize;
    let inside = picture.at(margin + 4, margin + 4);
    assert!(inside.3 >= 0xD0, "the card's surface");
    // A few pixels outside its edge the shadow is faint and not nothing.
    let shadow = picture.at(picture.width / 2, picture.height - 4);
    assert!(shadow.3 > 0 && shadow.3 < 0x60, "{shadow:?}");
    assert!(
        picture.any(
            PxRect {
                left: 0,
                top: 0,
                right: picture.width as i32,
                bottom: picture.height as i32
            },
            |(r, g, b, a)| a == 255 && r > 0xE0 && g > 0xE0 && b > 0xE0
        ),
        "the words are white on it"
    );
}

/// Ticks every 100 ms from `from` to `to`, as the window's timer does, and gives the last
/// answer.
fn ticks(f: &Fixture, from: u64, to: u64) -> Option<u32> {
    let mut answer = None;
    for now in (from..=to).step_by(100) {
        answer = f.chrome.tick(now, false).unwrap();
    }
    answer
}

#[test]
fn the_clock_stops_once_the_fades_and_the_pills_deadlines_are_done_and_the_pointer_wakes_it() {
    let f = Fixture::new();
    // The first presentation shows the pill for four seconds, and then it hides.
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    assert!(f.chrome.hit(f.centre("Quality")));
    assert!(ticks(&f, 0, 3_900).is_some());
    assert!(f.chrome.hit(f.centre("Quality")));
    ticks(&f, 4_000, 5_000);
    assert!(!f.chrome.hit(f.centre("Quality")));
    assert_eq!(ticks(&f, 5_100, 12_000), None);
    assert!(!f.chrome.wants_tick(12_000));
    // The pointer in the band brings the pill back, and the clock with it.
    f.chrome.pointer_moved(Some((500, 2)), false, 12_100);
    assert!(f.chrome.wants_tick(12_100));
    assert!(ticks(&f, 12_100, 12_500).is_some());
    assert!(f.chrome.hit(f.centre("Quality")));
}

#[test]
fn the_clock_runs_for_a_toast_that_waits_and_one_that_shows_and_stops_after_it_fades() {
    let f = Fixture::new();
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    assert_eq!(ticks(&f, 0, 20_000), None);
    f.chrome
        .show_toast("The connection is poor.".to_owned(), vec![]);
    assert!(f.chrome.wants_tick(20_000));
    assert!(ticks(&f, 20_000, 27_000).is_some());
    assert!(f.names().iter().any(|n| n == "The connection is poor."));
    assert_eq!(ticks(&f, 27_100, 40_000), None);
    assert!(!f.names().iter().any(|n| n == "The connection is poor."));
}

// The pill's anchor.

fn lparam(at: (i32, i32)) -> LPARAM {
    LPARAM((at.0 as isize & 0xffff) | ((at.1 as isize) << 16))
}

fn middle_x(bounds: PxRect) -> i32 {
    (bounds.left + bounds.right) / 2
}

#[test]
fn a_presenting_session_has_an_anchor_with_the_pill_hanging_under_it_and_a_connecting_one_none() {
    let f = Fixture::new();
    f.chrome.refresh(0).unwrap();
    assert!(!f.names().iter().any(|n| n == "Show toolbar"));
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    let anchor = f.named("Show toolbar");
    assert_eq!(anchor.control_type, ControlType::Button);
    let pill = f.named("Session controls").bounds;
    assert!(anchor.bounds.bottom <= pill.top, "the pill hangs under it");
    assert!((middle_x(anchor.bounds) - middle_x(pill)).abs() <= 2);
    assert!(f.chrome.hit(f.centre("Show toolbar")));
}

#[test]
fn dragging_the_anchor_takes_the_pill_along_sends_nothing_on_and_asks_to_save_the_place() {
    let f = Fixture::new();
    f.chrome.state_changed(SessionState::Presenting, 0);
    f.chrome.refresh(0).unwrap();
    let start = f.centre("Show toolbar");
    let pill_before = middle_x(f.named("Session controls").bounds);
    assert_eq!(
        f.chrome
            .pointer(WM_LBUTTONDOWN, WPARAM(1), lparam(start), 100),
        [Command::AnchorMoved]
    );
    assert!(f.chrome.is_capturing(), "the anchor holds the pointer");
    let to = (start.0 - 200, start.1 + 40);
    assert_eq!(
        f.chrome.pointer(WM_MOUSEMOVE, WPARAM(1), lparam(to), 120),
        [Command::AnchorMoved]
    );
    f.chrome.refresh(120).unwrap();
    let released = f.chrome.pointer(WM_LBUTTONUP, WPARAM(0), lparam(to), 140);
    assert!(!f.chrome.is_capturing());
    let [Command::AnchorMoved, Command::AnchorPlaced(fraction)] = released.as_slice() else {
        panic!("{released:?}");
    };
    let width = f64::from(f.client.0);
    assert!(
        (fraction * width - f64::from(start.0 - 200)).abs() <= 2.0,
        "{fraction} of {width}"
    );
    f.chrome.refresh(140).unwrap();
    let anchor = f.centre("Show toolbar");
    assert!(
        (anchor.0 - (start.0 - 200)).abs() <= 2,
        "along the edge only"
    );
    assert_eq!(anchor.1, start.1);
    let pill_after = middle_x(f.named("Session controls").bounds);
    assert!((pill_after - (pill_before - 200)).abs() <= 2);
    // A press and release that did not move asks for nothing to be saved.
    let here = lparam(anchor);
    f.chrome.pointer(WM_LBUTTONDOWN, WPARAM(1), here, 200);
    assert_eq!(
        f.chrome.pointer(WM_LBUTTONUP, WPARAM(0), here, 220),
        [Command::AnchorMoved]
    );
}
